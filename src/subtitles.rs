//! On-demand subtitle discovery across put.io, BSPlayer, and Stremio OpenSubtitles v3.
//! Provider credentials and stream URLs never enter UI models.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::Read,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    fileparser::parse_name,
    putio::{
        self,
        client::ApiError,
        types::{DirectoryNode, PutIoFile},
        PutioClient,
    },
};

pub const MAX_SUBTITLE_BYTES: usize = 5 * 1024 * 1024;
const MAX_CANDIDATES: usize = 40;
const STREMIO_SUBTITLES_BASE: &str = "https://opensubtitles-v3.strem.io/subtitles";
const CINEMETA_BASE: &str = "https://v3-cinemeta.strem.io/catalog";

#[derive(Clone, Debug, Default)]
pub struct SearchContext {
    pub imdb_id: Option<String>,
    pub is_series: bool,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub title_hint: Option<String>,
    pub year_hint: Option<i32>,
    pub manual_query: Option<String>,
    pub include_putio_mkv: bool,
}

#[derive(Clone, Debug)]
pub enum Download {
    Putio(String),
    BsPlayer(String),
    Stremio(String),
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub language: String,
    pub language_code: String,
    pub source: String,
    pub format: String,
    pub download: Download,
}

pub struct SearchResult {
    pub candidates: Vec<Candidate>,
    pub note: String,
}

/// Identity of `files.json` on disk; the cached index is reused until it changes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FilesStamp {
    modified: SystemTime,
    len: u64,
}

type FileIndex = Arc<HashMap<u64, PutIoFile>>;

fn files_index_cache() -> &'static Mutex<Option<(FilesStamp, FileIndex)>> {
    static CACHE: OnceLock<Mutex<Option<(FilesStamp, FileIndex)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn index_tree(node: &DirectoryNode, index: &mut HashMap<u64, PutIoFile>) {
    for file in &node.files {
        index.entry(file.id).or_insert_with(|| file.clone());
    }
    for child in &node.children {
        index_tree(child, index);
    }
}

/// Look up a file in the locally synced put.io tree. `files.json` is only parsed again when its
/// modification time or size changes, so repeated subtitle searches never re-read it from disk.
fn cached_file(file_id: u64) -> Option<PutIoFile> {
    let path = crate::storage::config_dir().ok()?.join("files.json");
    let metadata = std::fs::metadata(&path).ok()?;
    let stamp = FilesStamp {
        modified: metadata.modified().ok()?,
        len: metadata.len(),
    };
    let cache = files_index_cache();
    let cached = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|(cached_stamp, _)| *cached_stamp == stamp)
            .map(|(_, index)| index.clone())
    };
    let index = match cached {
        Some(index) => index,
        None => {
            let tree = crate::storage::files_store::FilesStore::load()
                .ok()?
                .read_tree()
                .ok()?;
            let mut index = HashMap::new();
            index_tree(&tree.root, &mut index);
            let index: FileIndex = Arc::new(index);
            *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((stamp, index.clone()));
            index
        }
    };
    index.get(&file_id).cloned()
}

fn putio_partial_note(count: usize) -> String {
    if count == 1 {
        "Found 1 put.io subtitle; searching OpenSubtitles…".into()
    } else {
        format!("Found {count} put.io subtitles; searching OpenSubtitles…")
    }
}

/// Searches put.io and external subtitle providers, publishing put.io candidates through
/// `partial` as soon as they are ranked while slower external providers (hashing, Cinemeta,
/// OpenSubtitles) are still running. The final result contains the complete, deduplicated list.
pub async fn search_progressive(
    client: &PutioClient,
    token: &str,
    file_id: u64,
    original_url: Option<String>,
    context: SearchContext,
    progress: impl Fn(&str),
    partial: impl Fn(Vec<Candidate>, String),
) -> Result<SearchResult> {
    if token.is_empty() {
        bail!("Sign in to put.io to search for subtitles.");
    }

    let manual_query = context
        .manual_query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_string);

    progress(if manual_query.is_some() {
        "Searching OpenSubtitles…"
    } else {
        "Searching put.io & OpenSubtitles…"
    });

    let stremio_http = stremio_http_client()?;

    // Manual query mode only needs the user's preferred subtitle languages (not the put.io file).
    if let Some(query) = manual_query {
        let languages = fetch_putio_languages(client, token).await?;
        let preferred_langs = preferred_language_set(&languages);
        let manual_result = tokio::time::timeout(
            Duration::from_secs(15),
            stremio_manual_search(&stremio_http, &query, &context, &preferred_langs),
        )
        .await;
        return match manual_result {
            Ok(Ok(result)) => Ok(result),
            _ => Err(anyhow!(
                "OpenSubtitles search is temporarily unavailable. Please try again."
            )),
        };
    }

    let file_fut = async {
        if let Some(file) = tokio::task::spawn_blocking(move || cached_file(file_id))
            .await
            .ok()
            .flatten()
        {
            return Ok(file);
        }
        putio::subtitles::file(client, token, file_id)
            .await
            .map_err(api_message)
    };
    let (file_res, languages_res) = tokio::join!(file_fut, fetch_putio_languages(client, token));
    let file = file_res?;
    let languages = languages_res?;
    let preferred_langs = preferred_language_set(&languages);

    let video_http = http_client()?;

    let file_name = file.name.clone();
    let file_size = file.size;

    let parsed = parse_name(&file_name, true);
    let season = context.season.or(parsed.season);
    let episode = context.episode.or_else(|| parsed.episodes.first().copied());
    let is_series = context.is_series || (season.is_some() && episode.is_some());
    let season_episode = if is_series {
        match (season, episode) {
            (Some(s), Some(e)) if s >= 0 && e > 0 => Some((s, e)),
            _ => None,
        }
    } else {
        None
    };

    // Run put.io listing completely in parallel with the HTTPS OpenSubtitles v3 pipeline
    // (computing the 64-bit video hash and resolving the IMDb ID concurrently first).
    let putio_fut = putio::subtitles::list(client, token, file_id);

    let stremio_pipeline_fut = async {
        let hash_fut = async {
            if file_size < 131072 {
                return None;
            }
            // Playing the downloaded copy: its path takes the place of the stream URL.
            if let Some(path) = original_url.clone().filter(|url| !url.starts_with("http")) {
                return tokio::task::spawn_blocking(move || compute_local_hash(path.as_ref()))
                    .await
                    .ok()?
                    .ok();
            }
            let url = match original_url {
                Some(url) => url,
                None => putio::stream::resolve_play_url(client, token, file_id)
                    .await
                    .ok()?,
            };
            tokio::time::timeout(
                Duration::from_secs(10),
                compute_remote_hash(&video_http, &url, file_size),
            )
            .await
            .ok()
            .and_then(|res| res.ok())
        };

        let imdb_fut = async {
            if is_series && season_episode.is_none() {
                return Ok(None);
            }
            if let Some(id) = context.imdb_id.as_deref().filter(|id| is_valid_imdb_id(id)) {
                return Ok(Some(id.to_string()));
            }
            let title = context
                .title_hint
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(&parsed.title);
            let year = context.year_hint.or(parsed.year);
            let kind = if is_series { "series" } else { "movie" };
            match tokio::time::timeout(
                Duration::from_secs(10),
                resolve_imdb_via_cinemeta(&stremio_http, kind, title, year),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(anyhow!("Cinemeta timed out")),
            }
        };

        let (video_hash, resolved_imdb) = tokio::join!(hash_fut, imdb_fut);

        let stremio_res = match resolved_imdb {
            Ok(Some(imdb_id)) => match tokio::time::timeout(
                Duration::from_secs(12),
                fetch_stremio_subtitles(
                    &stremio_http,
                    &imdb_id,
                    season_episode,
                    video_hash.as_deref(),
                    Some(file_size),
                    Some(&file_name),
                    &file_name,
                    &preferred_langs,
                ),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(anyhow!("OpenSubtitles timed out")),
            },
            Ok(None) => Ok(Vec::new()),
            Err(err) => Err(err),
        };

        (video_hash, stremio_res)
    };

    // Set once the external pipeline finishes, so put.io results are only published early
    // when they would actually arrive ahead of the complete list.
    let external_done = AtomicBool::new(false);
    let stremio_pipeline_fut = async {
        let output = stremio_pipeline_fut.await;
        external_done.store(true, Ordering::Release);
        output
    };

    let putio_branch_fut = async {
        let listed = putio_fut.await;
        let ranked = rank_putio_subtitles(listed, &context, &file_name, &preferred_langs);
        if let Ok(Some(ranked)) = &ranked {
            if !ranked.is_empty() && !external_done.load(Ordering::Acquire) {
                let early = finalize_candidates(ranked.clone());
                let note = putio_partial_note(early.len());
                partial(early, note);
            }
        }
        ranked
    };

    let (putio_ranked, (video_hash, stremio_res)) =
        tokio::join!(putio_branch_fut, stremio_pipeline_fut);

    let mut putio_failed = false;
    let mut putio_ranked: Vec<(u32, Candidate)> = match putio_ranked {
        Ok(Some(ranked)) => ranked,
        Ok(None) => {
            putio_failed = true;
            Vec::new()
        }
        Err(err) => return Err(err),
    };

    let mut external_failed = 0usize;
    let mut external_attempted = 1usize;

    let mut all_ranked = Vec::new();
    all_ranked.append(&mut putio_ranked);

    match stremio_res {
        Ok(ranked) => all_ranked.extend(ranked),
        Err(_) => {
            external_failed += 1;
        }
    }

    // Only fall back to BSPlayer (plaintext HTTP) when HTTPS providers produced no matches.
    if all_ranked.is_empty() {
        if let Some(ref hash) = video_hash {
            progress("Searching BSPlayer…");
            external_attempted += 1;
            let bsplayer_http = bsplayer_http_client()?;
            match tokio::time::timeout(
                Duration::from_secs(12),
                bsplayer_search_with_hash(&bsplayer_http, hash, file_size, &languages),
            )
            .await
            {
                Ok(Ok(candidates)) => {
                    for candidate in candidates {
                        if let Some(rank) = match_score(&file_name, &candidate.name) {
                            let lang_bonus = if preferred_langs.contains(&candidate.language_code) {
                                120
                            } else {
                                0
                            };
                            all_ranked.push((rank + lang_bonus + 180, candidate));
                        }
                    }
                }
                _ => {
                    external_failed += 1;
                }
            }
        }
    }

    let candidates = finalize_candidates(all_ranked);
    if !candidates.is_empty() {
        return Ok(SearchResult {
            candidates,
            note: String::new(),
        });
    }

    if putio_failed && external_failed == external_attempted {
        return Err(anyhow!(
            "Subtitle services are unavailable. Please try again."
        ));
    }

    Ok(SearchResult {
        candidates: Vec::new(),
        note: "No matching subtitles found. Try entering a title or IMDb ID above.".into(),
    })
}

/// Rank put.io's subtitle listing for `file_name`.
/// `Ok(None)` means put.io failed for a non-auth reason; an expired session is an error.
fn rank_putio_subtitles(
    listed: std::result::Result<Vec<putio::subtitles::Subtitle>, ApiError>,
    context: &SearchContext,
    file_name: &str,
    preferred_langs: &HashSet<String>,
) -> Result<Option<Vec<(u32, Candidate)>>> {
    let subtitles = match listed {
        Ok(subtitles) => subtitles,
        Err(ApiError::Unauthorized) => return Err(api_message(ApiError::Unauthorized)),
        Err(_) => return Ok(None),
    };
    Ok(Some(
        subtitles
            .into_iter()
            // Skip embedded MKV tracks only when the active stream already exposes them in mpv.
            .filter(|sub| context.include_putio_mkv || sub.source != "mkv")
            .filter_map(|sub| {
                let rank = match_score(file_name, &sub.name)?;
                let lang_code = normalize_lang_code(&sub.language_code);
                let lang_bonus = if preferred_langs.contains(&lang_code) {
                    120
                } else {
                    0
                };
                let source = match sub.source.as_str() {
                    "folder" => "put.io · Folder",
                    "mkv" => "put.io · MKV",
                    "opensubtitles" | "opensubtitles_rest" => "put.io · OpenSubtitles",
                    _ => "put.io",
                };
                let folder_bonus = if sub.source == "folder" { 80 } else { 0 };
                Some((
                    rank + lang_bonus + folder_bonus,
                    Candidate {
                        id: format!("putio:{}", sub.key),
                        name: sub.name,
                        language: if sub.language.trim().is_empty() {
                            display_language(&lang_code)
                        } else {
                            sub.language
                        },
                        language_code: lang_code,
                        source: source.into(),
                        format: "srt".into(),
                        download: Download::Putio(sub.key),
                    },
                ))
            })
            .collect(),
    ))
}

async fn fetch_putio_languages(client: &PutioClient, token: &str) -> Result<Vec<String>> {
    match putio::subtitles::languages(client, token).await {
        Ok(mut langs) => {
            langs.retain(|l| !l.trim().is_empty());
            if langs.is_empty() {
                Ok(vec!["eng".into()])
            } else {
                Ok(langs)
            }
        }
        Err(ApiError::Unauthorized) => Err(api_message(ApiError::Unauthorized)),
        Err(_) => Ok(vec!["eng".into()]),
    }
}

fn preferred_language_set(languages: &[String]) -> HashSet<String> {
    languages
        .iter()
        .map(|l| normalize_lang_code(l))
        .filter(|l| !l.is_empty())
        .collect()
}

fn finalize_candidates(mut ranked: Vec<(u32, Candidate)>) -> Vec<Candidate> {
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let mut seen_ids = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut out = Vec::new();
    for (_, candidate) in ranked {
        if !seen_ids.insert(candidate.id.clone()) {
            continue;
        }
        let dedup_key = (
            normalized(&candidate.name),
            candidate.language_code.clone(),
            candidate.source.clone(),
        );
        if !dedup_key.0.is_empty() && !seen_names.insert(dedup_key) {
            continue;
        }
        out.push(candidate);
        if out.len() >= MAX_CANDIDATES {
            break;
        }
    }
    out
}

fn api_message(error: ApiError) -> anyhow::Error {
    match error {
        ApiError::Unauthorized => {
            anyhow!("Your put.io session expired. Sign in again to search for subtitles.")
        }
        _ => anyhow!("Couldn't retrieve subtitles from put.io. Please try again."),
    }
}

fn normalized(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn title_tokens(s: &str) -> Vec<String> {
    let mut tokens: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| match w.to_ascii_lowercase().as_str() {
            "ii" | "two" => "2".to_string(),
            "iii" | "three" => "3".to_string(),
            "iv" | "four" => "4".to_string(),
            "v" | "five" => "5".to_string(),
            "vi" | "six" => "6".to_string(),
            "vii" | "seven" => "7".to_string(),
            "viii" | "eight" => "8".to_string(),
            "ix" | "nine" => "9".to_string(),
            "one" => "1".to_string(),
            "pt" => "part".to_string(),
            other => other.to_string(),
        })
        .collect();
    if tokens.len() > 1 && matches!(tokens[0].as_str(), "the" | "a" | "an") {
        tokens.remove(0);
    }
    tokens
}

fn titles_compatible(expected_title: &str, actual_title: &str) -> Option<u32> {
    let exp_norm = normalized(expected_title);
    let act_norm = normalized(actual_title);
    if exp_norm.is_empty() || act_norm.is_empty() {
        return Some(0);
    }
    if exp_norm == act_norm {
        return Some(50);
    }
    let exp_tokens = title_tokens(expected_title);
    let act_tokens = title_tokens(actual_title);
    if exp_tokens.is_empty() || act_tokens.is_empty() {
        return Some(0);
    }
    if exp_tokens == act_tokens {
        return Some(48);
    }
    if exp_tokens.join("") == act_tokens.join("") {
        return Some(45);
    }
    let exp_set: HashSet<&str> = exp_tokens.iter().map(String::as_str).collect();
    let act_set: HashSet<&str> = act_tokens.iter().map(String::as_str).collect();
    let shared = exp_set.intersection(&act_set).count();
    let max_len = exp_set.len().max(act_set.len());
    if shared == 0 || max_len == 0 {
        return None;
    }
    // Require strong overlap (at least 60% of the larger title's words) so e.g.
    // "Manhunt Unabomber" rejects "Manhunt" (1/2 = 0.50), while "Dune Part Two"
    // matches "Dune Part 2" (3/3 = 1.0) and minor subtitle punctuation/word diffs pass.
    if shared * 5 >= max_len * 3 {
        Some(35)
    } else {
        None
    }
}

fn strip_sub_ext(name: &str) -> String {
    name.rsplit_once('.')
        .filter(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "srt" | "vtt" | "ass" | "ssa" | "sub"
            )
        })
        .map_or(name.to_string(), |(s, _)| s.to_string())
}

/// Exclude explicit mismatches, retaining unlabelled sidecars for manual selection.
fn match_score(video: &str, subtitle: &str) -> Option<u32> {
    let expected = parse_name(video, true);
    let actual = parse_name(&strip_sub_ext(subtitle), true);
    if expected
        .season
        .zip(actual.season)
        .is_some_and(|(a, b)| a != b)
        || (!expected.episodes.is_empty()
            && !actual.episodes.is_empty()
            && expected.episodes != actual.episodes)
        || expected
            .year
            .zip(actual.year)
            .is_some_and(|(a, b)| (a - b).abs() > 1)
    {
        return None;
    }

    // When both identify an episode/year, conflicting titles are a real mismatch.
    let identifiable = !actual.episodes.is_empty() || actual.year.is_some();
    let title_bonus = match titles_compatible(&expected.title, &actual.title) {
        Some(bonus) => bonus,
        None if identifiable => return None,
        None => 0,
    };

    let mut score = title_bonus;
    if expected.year.is_some() && expected.year == actual.year {
        score += 10;
    }
    let video_stem = std::path::Path::new(video)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(video);
    if normalized(video_stem) == normalized(&strip_sub_ext(subtitle)) {
        score += 200;
    }
    if !expected.episodes.is_empty() && expected.episodes == actual.episodes {
        score += 30;
    }
    if !expected.encoder.is_empty() && expected.encoder.eq_ignore_ascii_case(&actual.encoder) {
        score += 15;
    }
    if !expected.resolution.is_empty() && expected.resolution == actual.resolution {
        score += 5;
    }
    if !expected.quality.is_empty() && expected.quality == actual.quality {
        score += 5;
    }
    Some(score)
}

fn is_valid_imdb_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed.len() >= 4
        && trimmed.len() <= 16
        && trimmed.starts_with("tt")
        && trimmed[2..].bytes().all(|b| b.is_ascii_digit())
}

fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

pub fn normalize_lang_code(code: &str) -> String {
    let trimmed = code.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "pt-br"
        | "pt_br"
        | "pb"
        | "pob"
        | "brazilian"
        | "portuguese-br"
        | "portuguese (brazil)" => return "pob".to_string(),
        _ => {}
    }
    let base = trimmed.split(['-', '_']).next().unwrap_or(&trimmed);
    match base {
        "en" | "eng" | "english" => "eng",
        "es" | "spa" | "esp" | "spanish" => "spa",
        "fr" | "fre" | "fra" | "french" => "fre",
        "de" | "ger" | "deu" | "german" => "ger",
        "ja" | "jpn" | "japanese" => "jpn",
        "pt" | "por" | "portuguese" => "por",
        "pb" | "pob" => "pob",
        "zh" | "chi" | "zho" | "chinese" => "chi",
        "ko" | "kor" | "korean" => "kor",
        "it" | "ita" | "italian" => "ita",
        "ru" | "rus" | "russian" => "rus",
        "ar" | "ara" | "arabic" => "ara",
        "nl" | "dut" | "nld" | "dutch" => "dut",
        "pl" | "pol" | "polish" => "pol",
        "tr" | "tur" | "turkish" => "tur",
        "sv" | "swe" | "swedish" => "swe",
        "no" | "nor" | "nob" | "norwegian" => "nor",
        "da" | "dan" | "danish" => "dan",
        "fi" | "fin" | "finnish" => "fin",
        "cs" | "cze" | "ces" | "czech" => "cze",
        "hu" | "hun" | "hungarian" => "hun",
        "ro" | "rum" | "ron" | "romanian" => "rum",
        "el" | "gre" | "ell" | "greek" => "gre",
        "he" | "heb" | "hebrew" => "heb",
        "hi" | "hin" | "hindi" => "hin",
        "id" | "ind" | "indonesian" => "ind",
        "vi" | "vie" | "vietnamese" => "vie",
        "th" | "tha" | "thai" => "tha",
        "uk" | "ukr" | "ukrainian" => "ukr",
        "bg" | "bul" | "bulgarian" => "bul",
        "hr" | "hrv" | "croatian" => "hrv",
        "sr" | "srp" | "serbian" => "srp",
        "sk" | "slo" | "slk" | "slovak" => "slo",
        other => other,
    }
    .to_string()
}

fn display_language(code: &str) -> String {
    match normalize_lang_code(code).as_str() {
        "eng" => "English".into(),
        "spa" => "Spanish".into(),
        "fre" => "French".into(),
        "ger" => "German".into(),
        "jpn" => "Japanese".into(),
        "por" => "Portuguese".into(),
        "pob" => "Portuguese (BR)".into(),
        "chi" => "Chinese".into(),
        "kor" => "Korean".into(),
        "ita" => "Italian".into(),
        "rus" => "Russian".into(),
        "ara" => "Arabic".into(),
        "dut" => "Dutch".into(),
        "pol" => "Polish".into(),
        "tur" => "Turkish".into(),
        "swe" => "Swedish".into(),
        "nor" => "Norwegian".into(),
        "dan" => "Danish".into(),
        "fin" => "Finnish".into(),
        "cze" => "Czech".into(),
        "hun" => "Hungarian".into(),
        "rum" => "Romanian".into(),
        "gre" => "Greek".into(),
        "heb" => "Hebrew".into(),
        "hin" => "Hindi".into(),
        "ind" => "Indonesian".into(),
        "vie" => "Vietnamese".into(),
        "tha" => "Thai".into(),
        "ukr" => "Ukrainian".into(),
        "bul" => "Bulgarian".into(),
        "hrv" => "Croatian".into(),
        "srp" => "Serbian".into(),
        "slo" => "Slovak".into(),
        "" => "Unknown".into(),
        other => other.to_uppercase(),
    }
}

#[derive(Debug, Deserialize)]
struct CinemetaResponse {
    #[serde(default)]
    metas: Vec<CinemetaMeta>,
}

#[derive(Debug, Deserialize)]
struct CinemetaMeta {
    #[serde(default)]
    id: String,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "releaseInfo")]
    release_info: Option<String>,
}

fn parse_cinemeta_best_imdb(body: &[u8], title: &str, year: Option<i32>) -> Result<Option<String>> {
    let parsed: CinemetaResponse =
        serde_json::from_slice(body).context("Invalid Cinemeta response")?;
    let mut best: Option<(i32, String)> = None;
    for meta in parsed.metas.into_iter().take(15) {
        let imdb = meta
            .imdb_id
            .as_deref()
            .filter(|id| is_valid_imdb_id(id))
            .or_else(|| is_valid_imdb_id(&meta.id).then_some(meta.id.as_str()));
        let Some(imdb) = imdb else {
            continue;
        };
        let meta_year = meta
            .release_info
            .as_deref()
            .and_then(|s| s.get(..4))
            .and_then(|y| y.parse::<i32>().ok());
        if let (Some(expected), Some(actual)) = (year, meta_year) {
            if (expected - actual).abs() > 1 {
                continue;
            }
        }
        let Some(title_score) = titles_compatible(title, &meta.name) else {
            continue;
        };
        let mut score = title_score as i32;
        if let (Some(expected), Some(actual)) = (year, meta_year) {
            if expected == actual {
                score += 25;
            } else {
                score += 10;
            }
        }
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, imdb.to_string()));
        }
    }
    Ok(best.map(|(_, id)| id))
}

async fn resolve_imdb_via_cinemeta(
    client: &Client,
    kind: &str,
    title: &str,
    year: Option<i32>,
) -> Result<Option<String>> {
    let query = title.trim();
    if query.is_empty() {
        return Ok(None);
    }
    let url = format!(
        "{CINEMETA_BASE}/{kind}/top/search={}.json",
        encode_uri_component(query)
    );
    let response = client.get(&url).send().await?;
    let bytes = limited(response, 512 * 1024).await?;
    parse_cinemeta_best_imdb(&bytes, query, year)
}

#[derive(Debug, Deserialize)]
struct StremioSubtitlesResponse {
    #[serde(default)]
    subtitles: Vec<StremioSubtitleItem>,
}

#[derive(Debug, Deserialize)]
struct StremioSubtitleItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    lang: String,
    #[serde(default)]
    m: Option<String>,
    #[serde(default, rename = "subtitleFileName")]
    subtitle_file_name: Option<String>,
    #[serde(default, rename = "movieReleaseName")]
    movie_release_name: Option<String>,
    #[serde(default, rename = "releaseGroup")]
    release_group: Option<String>,
    #[serde(default)]
    season: Option<i32>,
    #[serde(default)]
    episode: Option<i32>,
}

fn safe_stremio_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|host| {
                host == "strem.io"
                    || host.ends_with(".strem.io")
                    || host == "opensubtitles.org"
                    || host.ends_with(".opensubtitles.org")
                    || host == "opensubtitles.com"
                    || host.ends_with(".opensubtitles.com")
            })
    })
}

fn parse_stremio_subtitles(
    body: &[u8],
    reference_name: &str,
    expected_season: Option<i32>,
    expected_episode: Option<i32>,
    preferred_langs: &HashSet<String>,
) -> Result<Vec<(u32, Candidate)>> {
    let parsed: StremioSubtitlesResponse =
        serde_json::from_slice(body).context("Invalid OpenSubtitles v3 response")?;
    let expected = parse_name(reference_name, true);
    let video_stem = std::path::Path::new(reference_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(reference_name);

    let mut preferred_hits = Vec::new();
    let mut other_hits = Vec::new();
    let mut seen_urls = HashSet::new();

    for item in parsed.subtitles {
        if item.url.is_empty()
            || !safe_stremio_url(&item.url)
            || !seen_urls.insert(item.url.clone())
        {
            continue;
        }
        if expected_season
            .zip(item.season)
            .is_some_and(|(a, b)| b > 0 && a != b)
            || expected_episode
                .zip(item.episode)
                .is_some_and(|(a, b)| b > 0 && a != b)
        {
            continue;
        }

        let lang_code = normalize_lang_code(&item.lang);
        let raw_name = item
            .subtitle_file_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                item.movie_release_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or("OpenSubtitles");

        // Reject if subtitle filename explicitly declares a conflicting season/episode.
        let actual = parse_name(&strip_sub_ext(raw_name), true);
        if expected_season
            .zip(actual.season)
            .is_some_and(|(a, b)| a != b)
            || expected_episode
                .is_some_and(|ep| !actual.episodes.is_empty() && !actual.episodes.contains(&ep))
        {
            continue;
        }

        let is_hash_match = item.m.as_deref() == Some("h");
        let is_preferred_lang = preferred_langs.contains(&lang_code);

        let mut score: u32 = 100;
        if is_preferred_lang {
            score += 150;
        }
        if is_hash_match {
            score += 300;
        }
        if !reference_name.is_empty()
            && normalized(video_stem) == normalized(&strip_sub_ext(raw_name))
        {
            score += 200;
        }
        if !expected.encoder.is_empty()
            && (expected.encoder.eq_ignore_ascii_case(&actual.encoder)
                || item
                    .release_group
                    .as_deref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(&expected.encoder)))
        {
            score += 25;
        }
        if !expected.resolution.is_empty() && expected.resolution == actual.resolution {
            score += 10;
        }
        if !expected.quality.is_empty() && expected.quality == actual.quality {
            score += 10;
        }

        let format = raw_name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .filter(|ext| matches!(ext.as_str(), "srt" | "vtt" | "ass" | "ssa"))
            .unwrap_or_else(|| "srt".to_string());

        let id_suffix = if !item.id.is_empty() {
            item.id
        } else {
            format!("{:x}", Sha256::digest(item.url.as_bytes()))
        };
        let source = if is_hash_match {
            "OpenSubtitles · Hash match"
        } else {
            "OpenSubtitles"
        };

        let candidate = Candidate {
            id: format!("stremio:{id_suffix}"),
            name: raw_name.to_string(),
            language: display_language(&lang_code),
            language_code: lang_code,
            source: source.into(),
            format,
            download: Download::Stremio(item.url),
        };

        if is_preferred_lang {
            preferred_hits.push((score, candidate));
        } else {
            other_hits.push((score, candidate));
        }
    }

    // Prefer user's configured languages when available; fall back to all languages if none matched.
    if !preferred_hits.is_empty() {
        Ok(preferred_hits)
    } else {
        Ok(other_hits)
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_stremio_subtitles(
    client: &Client,
    imdb_id: &str,
    season_episode: Option<(i32, i32)>,
    video_hash: Option<&str>,
    file_size: Option<u64>,
    filename: Option<&str>,
    reference_name: &str,
    preferred_langs: &HashSet<String>,
) -> Result<Vec<(u32, Candidate)>> {
    if !is_valid_imdb_id(imdb_id) {
        return Ok(Vec::new());
    }
    let media_path = match season_episode {
        Some((season, episode)) => format!("series/{imdb_id}:{season}:{episode}"),
        None => format!("movie/{imdb_id}"),
    };
    let mut extras = Vec::new();
    if let Some(hash) = video_hash {
        extras.push(format!("videoHash={}", encode_uri_component(hash)));
    }
    if let Some(size) = file_size.filter(|s| *s > 0) {
        extras.push(format!("videoSize={size}"));
    }
    if let Some(name) = filename.filter(|n| !n.trim().is_empty()) {
        extras.push(format!("filename={}", encode_uri_component(name)));
    }
    let url = if extras.is_empty() {
        format!("{STREMIO_SUBTITLES_BASE}/{media_path}.json")
    } else {
        format!(
            "{STREMIO_SUBTITLES_BASE}/{media_path}/{}.json",
            extras.join("&")
        )
    };

    let response = client.get(&url).send().await?;
    let bytes = limited(response, MAX_SUBTITLE_BYTES).await?;
    let (exp_s, exp_e) = match season_episode {
        Some((s, e)) => (Some(s), Some(e)),
        None => (None, None),
    };
    parse_stremio_subtitles(&bytes, reference_name, exp_s, exp_e, preferred_langs)
}

#[derive(Debug, PartialEq, Eq)]
struct ManualQuery {
    direct_imdb: Option<String>,
    title: String,
    year: Option<i32>,
    explicit_se: Option<(i32, i32)>,
    inherited_se: Option<(i32, i32)>,
}

fn parse_manual_query(query: &str, context: &SearchContext) -> ManualQuery {
    let trimmed = query.trim();
    let parsed = parse_name(trimmed, false);
    let direct_imdb = trimmed
        .split_whitespace()
        .find(|tok| is_valid_imdb_id(tok))
        .map(str::to_string);

    let has_explicit_se = parsed.season.is_some() || !parsed.episodes.is_empty();
    let explicit_se = if has_explicit_se {
        match (
            parsed.season.or(context.season),
            parsed.episodes.first().copied().or(context.episode),
        ) {
            (Some(s), Some(e)) if s >= 0 && e > 0 => Some((s, e)),
            _ => None,
        }
    } else {
        None
    };

    let inherited_se = if context.is_series {
        match (context.season, context.episode) {
            (Some(s), Some(e)) if s >= 0 && e > 0 => Some((s, e)),
            _ => None,
        }
    } else {
        None
    };

    let title = if parsed.title.trim().is_empty() {
        trimmed.to_string()
    } else {
        parsed.title
    };
    ManualQuery {
        direct_imdb,
        title,
        year: parsed.year,
        explicit_se,
        inherited_se,
    }
}

fn empty_manual_note(query: &str) -> String {
    format!(
        "No subtitles found for \"{query}\". Try a different title or IMDb ID (e.g. tt15239678)."
    )
}

async fn stremio_manual_search(
    client: &Client,
    query: &str,
    context: &SearchContext,
    preferred_langs: &HashSet<String>,
) -> Result<SearchResult> {
    let parsed = parse_manual_query(query, context);

    // Case 1: Explicit IMDb ID (e.g. "tt15239678" or "tt0903747 S01E02").
    if let Some(imdb_id) = parsed.direct_imdb {
        if let Some(se) = parsed.explicit_se {
            let ranked = fetch_stremio_subtitles(
                client,
                &imdb_id,
                Some(se),
                None,
                None,
                None,
                query,
                preferred_langs,
            )
            .await?;
            return Ok(manual_search_result(query, ranked));
        }
        if let Some(se) = parsed.inherited_se {
            let primary = fetch_stremio_subtitles(
                client,
                &imdb_id,
                Some(se),
                None,
                None,
                None,
                query,
                preferred_langs,
            )
            .await;
            if let Ok(ranked) = &primary {
                if !ranked.is_empty() {
                    return Ok(manual_search_result(query, ranked.clone()));
                }
            }
            // Fall back to movie endpoint when typing a movie IMDb ID while watching a series.
            return match fetch_stremio_subtitles(
                client,
                &imdb_id,
                None,
                None,
                None,
                None,
                query,
                preferred_langs,
            )
            .await
            {
                Ok(ranked) => Ok(manual_search_result(query, ranked)),
                Err(_) if primary.is_ok() => Ok(manual_search_result(query, Vec::new())),
                Err(err) => Err(err),
            };
        }
        let ranked = fetch_stremio_subtitles(
            client,
            &imdb_id,
            None,
            None,
            None,
            None,
            query,
            preferred_langs,
        )
        .await?;
        return Ok(manual_search_result(query, ranked));
    }

    // Case 2: Title with explicit S/E -> resolve series only.
    if let Some(se) = parsed.explicit_se {
        let Some(imdb_id) =
            resolve_imdb_via_cinemeta(client, "series", &parsed.title, parsed.year).await?
        else {
            return Ok(manual_search_result(query, Vec::new()));
        };
        let ranked = fetch_stremio_subtitles(
            client,
            &imdb_id,
            Some(se),
            None,
            None,
            None,
            query,
            preferred_langs,
        )
        .await?;
        return Ok(manual_search_result(query, ranked));
    }

    // Case 3: Title without explicit S/E -> preserve Cinemeta media kind so a series ID is never
    // sent to Stremio's movie/{id} endpoint.
    let (movie_res, series_res) = tokio::join!(
        resolve_imdb_via_cinemeta(client, "movie", &parsed.title, parsed.year),
        resolve_imdb_via_cinemeta(client, "series", &parsed.title, parsed.year),
    );
    let (movie_id, series_id) = match (movie_res, series_res) {
        (Err(err), Err(_)) => return Err(err),
        (Err(err), Ok(None)) if parsed.inherited_se.is_none() => return Err(err),
        (Ok(None), Err(err)) if parsed.inherited_se.is_some() => return Err(err),
        (m, s) => (m.ok().flatten(), s.ok().flatten()),
    };

    if let Some(se) = parsed.inherited_se {
        if let Some(series_imdb) = series_id {
            let primary = fetch_stremio_subtitles(
                client,
                &series_imdb,
                Some(se),
                None,
                None,
                None,
                query,
                preferred_langs,
            )
            .await;
            if let Ok(ranked) = &primary {
                if !ranked.is_empty() {
                    return Ok(manual_search_result(query, ranked.clone()));
                }
            }
            if let Some(movie_imdb) = movie_id {
                return match fetch_stremio_subtitles(
                    client,
                    &movie_imdb,
                    None,
                    None,
                    None,
                    None,
                    query,
                    preferred_langs,
                )
                .await
                {
                    Ok(ranked) => Ok(manual_search_result(query, ranked)),
                    Err(_) if primary.is_ok() => Ok(manual_search_result(query, Vec::new())),
                    Err(err) => Err(err),
                };
            }
            return primary.map(|ranked| manual_search_result(query, ranked));
        }
    }

    if let Some(movie_imdb) = movie_id {
        let ranked = fetch_stremio_subtitles(
            client,
            &movie_imdb,
            None,
            None,
            None,
            None,
            query,
            preferred_langs,
        )
        .await?;
        return Ok(manual_search_result(query, ranked));
    }

    if series_id.is_some() {
        return Ok(SearchResult {
            candidates: Vec::new(),
            note: format!(
                "Found a TV series for \"{query}\". Add a season and episode (e.g. \"{query} S01E01\")."
            ),
        });
    }

    Ok(manual_search_result(query, Vec::new()))
}

fn manual_search_result(query: &str, ranked: Vec<(u32, Candidate)>) -> SearchResult {
    let candidates = finalize_candidates(ranked);
    if candidates.is_empty() {
        SearchResult {
            candidates,
            note: empty_manual_note(query),
        }
    } else {
        SearchResult {
            candidates,
            note: String::new(),
        }
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true)
        .user_agent("PutMPV/1.0")
}

/// Return the client stored in `cell`, building it on first use. `Client` is a cheap
/// `Arc` handle, so every caller shares one connection pool (and its TLS sessions).
fn shared_client(
    cell: &'static OnceLock<Client>,
    build: impl FnOnce() -> Result<Client>,
) -> Result<Client> {
    if let Some(client) = cell.get() {
        return Ok(client.clone());
    }
    let client = build()?;
    // A concurrent caller may have won the race; either client is equivalent.
    Ok(cell.get_or_init(|| client).clone())
}

pub(crate) fn http_client() -> Result<Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    shared_client(&CLIENT, || Ok(client_builder().build()?))
}

fn allowlisted_http_client(allowed: fn(&str) -> bool) -> Result<Client> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            attempt.error("too many redirects")
        } else if allowed(attempt.url().as_str()) {
            attempt.follow()
        } else {
            attempt.error("blocked redirect to disallowed host")
        }
    });
    Ok(client_builder().redirect(policy).build()?)
}

fn stremio_http_client() -> Result<Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    shared_client(&CLIENT, || allowlisted_http_client(safe_stremio_url))
}

fn bsplayer_http_client() -> Result<Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    shared_client(&CLIENT, || {
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if safe_subtitle_url(attempt.url().as_str()) {
                attempt.follow()
            } else {
                attempt.error("blocked redirect to disallowed host")
            }
        });
        // BSPlayer serves gzipped subtitle payloads manually decompressed below;
        // disable reqwest auto-gzip so Content-Encoding: gzip never double-decompresses.
        Ok(client_builder().no_gzip().redirect(policy).build()?)
    })
}

async fn limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if !response.status().is_success() {
        bail!("Subtitle service returned an error");
    }
    if response.content_length().is_some_and(|n| n > limit as u64) {
        bail!("Subtitle response is too large");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > limit {
            bail!("Subtitle response is too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn range(client: &Client, url: &str, start: u64, size: u64) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .header("Range", format!("bytes={start}-{}", start + 65535))
        .header("Accept-Encoding", "identity")
        .send()
        .await?;
    let expected = format!("bytes {start}-{}/{size}", start + 65535);
    if response.status() != StatusCode::PARTIAL_CONTENT
        || response
            .headers()
            .get("Content-Range")
            .and_then(|v| v.to_str().ok())
            != Some(expected.as_str())
    {
        bail!("The original video does not support byte ranges");
    }
    let data = limited(response, 65536).await?;
    if data.len() != 65536 {
        bail!("Incomplete video byte range");
    }
    Ok(data)
}

pub(crate) async fn compute_remote_hash(client: &Client, url: &str, size: u64) -> Result<String> {
    if size < 131072 {
        bail!("Video too small to identify");
    }
    let (first, last) = tokio::try_join!(
        range(client, url, 0, size),
        range(client, url, size - 65536, size)
    )?;
    movie_hash(size, &first, &last)
}

/// The same hash for a file on this device.
pub(crate) fn compute_local_hash(path: &std::path::Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size < 131072 {
        bail!("Video too small to identify");
    }
    let mut first = vec![0; 65536];
    let mut last = vec![0; 65536];
    file.read_exact(&mut first)?;
    file.seek(SeekFrom::End(-65536))?;
    file.read_exact(&mut last)?;
    movie_hash(size, &first, &last)
}

fn movie_hash(size: u64, first: &[u8], last: &[u8]) -> Result<String> {
    if size < 131072 || first.len() != 65536 || last.len() != 65536 {
        bail!("Invalid hash input");
    }
    let hash = first
        .as_chunks::<8>()
        .0
        .iter()
        .chain(last.as_chunks::<8>().0.iter())
        .fold(size, |sum, bytes| {
            sum.wrapping_add(u64::from_le_bytes(*bytes))
        });
    Ok(format!("{hash:016x}"))
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

async fn soap(client: &Client, endpoint: &str, action: &str, params: &str) -> Result<String> {
    let body = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><SOAP-ENV:Envelope xmlns:SOAP-ENV=\"http://schemas.xmlsoap.org/soap/envelope/\" xmlns:SOAP-ENC=\"http://schemas.xmlsoap.org/soap/encoding/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:ns1=\"{endpoint}\"><SOAP-ENV:Body SOAP-ENV:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><ns1:{action}>{params}</ns1:{action}></SOAP-ENV:Body></SOAP-ENV:Envelope>");
    let response = client
        .post(endpoint)
        .header("User-Agent", "BSPlayer/2.x (1022.12360)")
        .header("Content-Type", "text/xml; charset=utf-8")
        .header(
            "SOAPAction",
            format!("\"http://api.bsplayer-subtitles.com/v1.php#{action}\""),
        )
        .body(body)
        .send()
        .await?;
    String::from_utf8(limited(response, MAX_SUBTITLE_BYTES).await?)
        .context("Invalid subtitle response encoding")
}

fn child<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> &'a str {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == name)
        .and_then(|n| n.text())
        .unwrap_or("")
}

fn parse_bsplayer(xml: &str, hash: &str, size: u64) -> Result<Vec<Candidate>> {
    let doc = roxmltree::Document::parse(xml)?;
    if !doc
        .descendants()
        .any(|n| n.has_tag_name("status") && n.text() == Some("OK"))
    {
        bail!("BSPlayer search failed");
    }
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    for item in doc.descendants().filter(|n| n.has_tag_name("item")) {
        let id = child(item, "subID");
        let format = child(item, "subFormat")
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if id.is_empty()
            || !seen.insert(id.to_string())
            || !matches!(format.as_str(), "srt" | "ass" | "ssa" | "vtt")
        {
            continue;
        }
        let matched_hash = child(item, "movieHash");
        // BSPlayer uses 0 for an unknown size, including real hash-matched results.
        let matched_size = child(item, "movieSize")
            .parse::<u64>()
            .ok()
            .filter(|size| *size > 0);
        if (!matched_hash.is_empty() && !matched_hash.eq_ignore_ascii_case(hash))
            || matched_size.is_some_and(|s| s != size)
        {
            continue;
        }
        let url = child(item, "subDownloadLink");
        if !safe_subtitle_url(url) {
            continue;
        }
        let name = child(item, "subName");
        let lang_code = normalize_lang_code(child(item, "subLang"));
        results.push(Candidate {
            id: format!("bsplayer:{id}"),
            name: if name.is_empty() {
                format!("Subtitle {id}")
            } else {
                name.into()
            },
            language: display_language(&lang_code),
            language_code: lang_code,
            source: "BSPlayer · Hash match".into(),
            format,
            download: Download::BsPlayer(url.into()),
        });
    }
    Ok(results)
}

fn safe_subtitle_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|host| {
                host == "bsplayer-subtitles.com" || host.ends_with(".bsplayer-subtitles.com")
            })
    })
}

async fn bsplayer_search_with_hash(
    client: &Client,
    hash: &str,
    size: u64,
    languages: &[String],
) -> Result<Vec<Candidate>> {
    for host in ["s1", "s5"] {
        let endpoint = format!("http://{host}.api.bsplayer-subtitles.com/v1.php");
        let attempt: Result<Vec<Candidate>> = async {
            let login = soap(
                client,
                &endpoint,
                "logIn",
                "<username></username><password></password><AppID>BSPlayer v2.67</AppID>",
            )
            .await?;
            let handle = {
                let doc = roxmltree::Document::parse(&login)?;
                let result = doc
                    .descendants()
                    .find(|n| n.has_tag_name("return"))
                    .context("No session response")?;
                if child(result, "status") != "OK" {
                    bail!("BSPlayer session failed");
                }
                child(result, "data").to_string()
            };
            if handle.is_empty() {
                bail!("Empty session");
            }
            let params = format!(
                "<handle>{}</handle><movieHash>{hash}</movieHash><movieSize>{size}</movieSize><languageId>{}</languageId><imdbId>*</imdbId>",
                xml_escape(&handle),
                xml_escape(&languages.join(","))
            );
            let response = soap(client, &endpoint, "searchSubtitles", &params).await;
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                soap(
                    client,
                    &endpoint,
                    "logOut",
                    &format!("<handle>{}</handle>", xml_escape(&handle)),
                ),
            )
            .await;
            parse_bsplayer(&response?, hash, size)
        }
        .await;
        if let Ok(results) = attempt {
            return Ok(results);
        }
    }
    bail!("BSPlayer is unavailable")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Utf16Order {
    Little,
    Big,
}

/// Detect UTF-16 text: by byte-order mark, or (BOM-less) by a strict pattern where every code
/// unit of the opening sample is printable ASCII/whitespace with a zero high byte. Arbitrary
/// binary data containing NULs never satisfies the BOM-less pattern.
fn detect_utf16(bytes: &[u8]) -> Option<(Utf16Order, usize)> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        // FF FE 00 00 is a UTF-32 LE BOM; leave it to the binary check.
        if bytes.len() >= 4 && bytes[2] == 0 && bytes[3] == 0 {
            return None;
        }
        return Some((Utf16Order::Little, 2));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Some((Utf16Order::Big, 2));
    }
    let sample = &bytes[..bytes.len().min(512)];
    if sample.len() < 16 {
        return None;
    }
    let ascii_unit = |text: u8, zero: u8| {
        zero == 0 && (text.is_ascii_graphic() || matches!(text, b' ' | b'\t' | b'\r' | b'\n'))
    };
    let pairs = sample.chunks_exact(2);
    if pairs.clone().all(|p| ascii_unit(p[0], p[1])) {
        Some((Utf16Order::Little, 0))
    } else if pairs.clone().all(|p| ascii_unit(p[1], p[0])) {
        Some((Utf16Order::Big, 0))
    } else {
        None
    }
}

/// Decode UTF-16 (after its BOM, if any) to UTF-8. A dangling odd trailing byte is ignored and
/// unpaired surrogates become U+FFFD rather than failing the whole file.
fn decode_utf16(bytes: &[u8], order: Utf16Order) -> String {
    let units = bytes.chunks_exact(2).map(|pair| match order {
        Utf16Order::Little => u16::from_le_bytes([pair[0], pair[1]]),
        Utf16Order::Big => u16::from_be_bytes([pair[0], pair[1]]),
    });
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Validate a downloaded subtitle and return the bytes to store for mpv: UTF-16 payloads are
/// transcoded to UTF-8 first; every other payload is returned unchanged.
fn validate_content<'a>(bytes: &'a [u8], format: &str) -> Result<Cow<'a, [u8]>> {
    if bytes.is_empty() || bytes.len() > MAX_SUBTITLE_BYTES {
        bail!("Subtitle file is empty or too large");
    }
    let bytes: Cow<'a, [u8]> = match detect_utf16(bytes) {
        Some((order, bom)) => {
            let decoded = decode_utf16(&bytes[bom..], order).into_bytes();
            if decoded.is_empty() || decoded.len() > MAX_SUBTITLE_BYTES {
                bail!("Subtitle file is empty or too large");
            }
            Cow::Owned(decoded)
        }
        None => Cow::Borrowed(bytes),
    };
    // Providers may supply a legacy 8-bit encoding; MPV handles decoding. Reject binary/HTML
    // responses (UTF-16 has already been decoded, so a NUL here means genuinely binary data).
    if bytes.contains(&0) {
        bail!("Unsupported binary subtitle file");
    }
    let text = String::from_utf8_lossy(&bytes);
    let lower = text.to_ascii_lowercase();
    if lower.contains("<html") || lower.contains("<!doctype html") {
        bail!("The provider returned a web page instead of subtitles");
    }
    let valid = match format {
        "srt" | "vtt" => text
            .lines()
            .any(|l| l.contains("-->") && l.chars().any(|c| c.is_ascii_digit())),
        "ass" | "ssa" => lower.contains("[events]") && lower.contains("dialogue:"),
        _ => false,
    };
    if !valid {
        bail!("The provider returned an invalid subtitle file");
    }
    drop(text);
    Ok(bytes)
}

fn decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    let reader: Box<dyn Read + '_> = if bytes.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::read::GzDecoder::new(bytes))
    } else {
        Box::new(flate2::read::ZlibDecoder::new(bytes))
    };
    let mut output = Vec::new();
    reader
        .take(MAX_SUBTITLE_BYTES as u64 + 1)
        .read_to_end(&mut output)?;
    if output.len() > MAX_SUBTITLE_BYTES {
        bail!("Subtitle file is too large");
    }
    Ok(output)
}

pub async fn download(
    client: &PutioClient,
    token: &str,
    file_id: u64,
    candidate: &Candidate,
) -> Result<PathBuf> {
    let key = format!(
        "{:x}",
        Sha256::digest(format!("{file_id}:{}", candidate.id).as_bytes())
    );
    let dir = crate::storage::config_dir()?.join("subtitles");
    let path = dir.join(format!("{key}.{}", candidate.format));
    if let Ok(metadata) = tokio::fs::metadata(&path).await {
        if metadata.len() <= MAX_SUBTITLE_BYTES as u64 {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                if validate_content(&bytes, &candidate.format).is_ok() {
                    return Ok(path);
                }
            }
        }
    }
    let bytes = match &candidate.download {
        Download::Putio(key) => {
            putio::subtitles::download(client, token, file_id, key, MAX_SUBTITLE_BYTES)
                .await
                .map_err(api_message)?
        }
        Download::BsPlayer(url) => {
            if !safe_subtitle_url(url) {
                bail!("Invalid subtitle download address");
            }
            let response = bsplayer_http_client()?
                .get(url)
                .header("User-Agent", "BSPlayer/2.x (1022.12360)")
                .send()
                .await?;
            let raw = limited(response, MAX_SUBTITLE_BYTES).await?;
            if raw.starts_with(&[0x1f, 0x8b]) || (raw.len() >= 2 && raw[0] == 0x78) {
                decompress(&raw)?
            } else {
                raw
            }
        }
        Download::Stremio(url) => {
            if !safe_stremio_url(url) {
                bail!("Invalid subtitle download address");
            }
            let response = stremio_http_client()?.get(url).send().await?;
            let raw = limited(response, MAX_SUBTITLE_BYTES).await?;
            if raw.starts_with(&[0x1f, 0x8b]) {
                decompress(&raw)?
            } else {
                raw
            }
        }
    };
    // Store clean UTF-8 when the provider sent UTF-16 so mpv always reads it reliably.
    let bytes = validate_content(&bytes, &candidate.format)?.into_owned();
    tokio::fs::create_dir_all(&dir).await?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let temp = dir.join(format!(".{key}-{nonce}.tmp"));
    tokio::fs::write(&temp, bytes).await?;
    if let Err(error) = tokio::fs::rename(&temp, &path).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(error.into());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn serve_response(status: &str, headers: &str, body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 8192];
            let n = socket.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
            assert!(request.contains("range: bytes=0-65535"));
            assert!(request.contains("accept-encoding: identity"));
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });
        format!("http://{address}/original.mkv")
    }

    #[tokio::test]
    async fn only_hashes_complete_original_byte_ranges() {
        let client = http_client().unwrap();
        let url = serve_response(
            "206 Partial Content",
            "Content-Range: bytes 0-65535/200000\r\nContent-Length: 65536\r\n",
            vec![7; 65536],
        )
        .await;
        assert_eq!(
            range(&client, &url, 0, 200000).await.unwrap(),
            vec![7; 65536]
        );
        // Reject servers that ignore Range before reading a potentially huge video body.
        let url = serve_response("200 OK", "Content-Length: 200000\r\n", Vec::new()).await;
        assert!(range(&client, &url, 0, 200000).await.is_err());
        let url = serve_response(
            "206 Partial Content",
            "Content-Range: bytes 0-65535/999999\r\nContent-Length: 65536\r\n",
            Vec::new(),
        )
        .await;
        assert!(range(&client, &url, 0, 200000).await.is_err());
        let url = serve_response(
            "206 Partial Content",
            "Content-Range: bytes 0-65535/200000\r\nContent-Length: 8\r\n",
            vec![0; 8],
        )
        .await;
        assert!(range(&client, &url, 0, 200000).await.is_err());
    }

    #[tokio::test]
    async fn allowlisted_client_blocks_disallowed_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = socket.read(&mut request).await;
            let response = "HTTP/1.1 302 Found\r\nLocation: https://evil.example/sub.srt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(response.as_bytes()).await;
        });

        let client = allowlisted_http_client(safe_stremio_url).unwrap();
        let err = client
            .get(format!("http://{address}/sub"))
            .send()
            .await
            .unwrap_err();
        assert!(err.is_redirect());
    }

    #[test]
    fn normalizes_brazilian_portuguese_separately_from_portuguese() {
        assert_eq!(normalize_lang_code("pt-BR"), "pob");
        assert_eq!(normalize_lang_code("pt_BR"), "pob");
        assert_eq!(normalize_lang_code("pob"), "pob");
        assert_eq!(normalize_lang_code("pb"), "pob");
        assert_eq!(normalize_lang_code("pt-PT"), "por");
        assert_eq!(normalize_lang_code("pt"), "por");
    }

    #[test]
    fn rejects_wrong_episodes_and_different_shows() {
        let video = "Manhunt Unabomber S01E07 Lincoln.mkv";
        assert!(match_score(video, "Manhunt Unabomber S01E07 Lincoln.srt").is_some());
        assert!(match_score(video, "Manhunt.Unabomber.S01E07.WEBRip.x264-RARBG.srt").is_some());
        assert!(
            match_score(video, "Manhunt-Unabomber.S01E04.720p.HDTV.x264-CRiMSON.srt").is_none()
        );
        assert!(match_score(
            video,
            "Manhunt.2024.S01E07.ATVP.WEB-DL.DDP5.1.H.264-NTb.en[cc].srt"
        )
        .is_none());
        assert!(match_score(
            video,
            "Land of the Giants (1968) - S01E07 - Manhunt.eng.srt"
        )
        .is_none());
        assert!(match_score("Dune.2021.1080p.mkv", "Dune.1984.srt").is_none());
        assert!(match_score(video, "English.srt").is_some());
        assert!(
            match_score(video, "Manhunt Unabomber S01E07 Lincoln.srt")
                > match_score(video, "Manhunt.Unabomber.S01E07.WEBRip.x264-RARBG.srt")
        );
    }

    #[test]
    fn fuzzy_title_and_year_tolerance_accepts_popular_movie_variants() {
        assert!(match_score(
            "Dune.Part.Two.2024.1080p.WEB-DL.mkv",
            "Dune.Part.2.2024.BluRay.srt"
        )
        .is_some());
        assert!(match_score("The.Matrix.1999.1080p.mkv", "Matrix.1999.BluRay.srt").is_some());
        assert!(match_score("Past.Lives.2023.1080p.mkv", "Past.Lives.2024.WEB-DL.srt").is_some());
        // Still rejects large year differences.
        assert!(match_score("Dune.2021.1080p.mkv", "Dune.1984.BluRay.srt").is_none());
    }

    #[test]
    fn hashes_little_endian_words_and_wraps() {
        let first = vec![255; 65536];
        let last = vec![0; 65536];
        assert_eq!(
            movie_hash(131072, &first, &last).unwrap(),
            format!("{:016x}", 131072_u64 - 8192)
        );
        assert!(movie_hash(10, &first, &last).is_err());
        assert!(movie_hash(131072, &[0; 8], &last).is_err());
    }

    #[test]
    fn validates_downloads_and_bounded_decompression() {
        use std::io::Write;
        let srt = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";
        assert!(validate_content(srt, "srt").is_ok());
        assert!(validate_content(b"<html>error --></html>", "srt").is_err());
        assert!(validate_content(b"", "srt").is_err());
        assert!(validate_content(
            b"[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello",
            "ass"
        )
        .is_ok());
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(srt).unwrap();
        assert_eq!(decompress(&gzip.finish().unwrap()).unwrap(), srt);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&vec![b'a'; MAX_SUBTITLE_BYTES + 1]).unwrap();
        assert!(decompress(&gzip.finish().unwrap()).is_err());
    }

    fn encode_utf16(text: &str, order: Utf16Order, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let units = bom
            .then_some(0xFEFF_u16)
            .into_iter()
            .chain(text.encode_utf16());
        for unit in units {
            match order {
                Utf16Order::Little => out.extend_from_slice(&unit.to_le_bytes()),
                Utf16Order::Big => out.extend_from_slice(&unit.to_be_bytes()),
            }
        }
        out
    }

    #[test]
    fn accepts_and_transcodes_utf16_srt_and_ass() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nHéllo — 你好\n";
        let ass =
            "[Script Info]\n[Events]\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Grüße\n";
        for order in [Utf16Order::Little, Utf16Order::Big] {
            let encoded = encode_utf16(srt, order, true);
            assert_eq!(
                &encoded[..2],
                if order == Utf16Order::Little {
                    &[0xFF, 0xFE]
                } else {
                    &[0xFE, 0xFF]
                }
            );
            assert_eq!(
                validate_content(&encoded, "srt").unwrap().as_ref(),
                srt.as_bytes(),
                "{order:?} SRT"
            );
            let encoded = encode_utf16(ass, order, true);
            assert_eq!(
                validate_content(&encoded, "ass").unwrap().as_ref(),
                ass.as_bytes(),
                "{order:?} ASS"
            );
            // BOM-less ASCII UTF-16 is recognised by its strict zero-high-byte pattern.
            let ascii = "1\n00:00:01,000 --> 00:00:02,000\nHello there\n";
            assert_eq!(
                validate_content(&encode_utf16(ascii, order, false), "srt")
                    .unwrap()
                    .as_ref(),
                ascii.as_bytes(),
                "{order:?} BOM-less SRT"
            );
            // A dangling odd byte is dropped instead of panicking.
            let mut odd = encode_utf16(srt, order, true);
            odd.push(0x41);
            assert_eq!(
                validate_content(&odd, "srt").unwrap().as_ref(),
                srt.as_bytes()
            );
            // UTF-16 that isn't a subtitle is still rejected.
            assert!(
                validate_content(&encode_utf16("just some text here", order, true), "srt").is_err()
            );
            assert!(validate_content(
                &encode_utf16("<!DOCTYPE html><html>00:00 --> 1</html>", order, true),
                "srt"
            )
            .is_err());
        }
        // Plain UTF-8 passes through without copying.
        assert!(matches!(
            validate_content(srt.as_bytes(), "srt").unwrap(),
            Cow::Borrowed(_)
        ));
        // Truncated BOM-only payloads fail cleanly.
        assert!(validate_content(&[0xFF, 0xFE], "srt").is_err());
        assert!(validate_content(&[0xFE, 0xFF, 0x00], "srt").is_err());
    }

    #[test]
    fn still_rejects_binary_payloads_with_nul_bytes() {
        let cue = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x01\0\0\0\x01\0\x08\x06\0\0\0".to_vec();
        png.extend_from_slice(cue);
        assert!(validate_content(&png, "srt").is_err());
        let mut elf = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0\x01\0\0\0".to_vec();
        elf.extend_from_slice(cue);
        assert!(validate_content(&elf, "srt").is_err());
        let stray = b"1\n00:00:01,000 --> 00:00:02,000\n\0Hello\0 world\n";
        assert!(validate_content(stray, "srt").is_err());
        let mut noise: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        noise[7] = 0;
        noise.extend_from_slice(cue);
        assert!(validate_content(&noise, "srt").is_err());
        // A UTF-32 LE BOM is not mistaken for UTF-16 LE.
        let mut utf32 = vec![0xFF, 0xFE, 0, 0];
        for c in "1\n00:00:01,000 --> 00:00:02,000\nHi\n".chars() {
            utf32.extend_from_slice(&(c as u32).to_le_bytes());
        }
        assert!(validate_content(&utf32, "srt").is_err());
    }

    #[test]
    fn putio_partial_note_counts_results() {
        assert_eq!(
            putio_partial_note(1),
            "Found 1 put.io subtitle; searching OpenSubtitles…"
        );
        assert_eq!(
            putio_partial_note(3),
            "Found 3 put.io subtitles; searching OpenSubtitles…"
        );
    }

    #[test]
    fn shared_clients_are_reused() {
        assert!(http_client().is_ok());
        assert!(http_client().is_ok());
        assert!(stremio_http_client().is_ok());
        assert!(bsplayer_http_client().is_ok());
    }

    #[test]
    fn parses_soap_candidates_and_rejects_conflicting_hashes() {
        let xml = r#"<Envelope><return><result><status>OK</status></result><data><item><subID>42</subID><subName>Example.srt</subName><subFormat>srt</subFormat><subLang>eng</subLang><movieHash>abc</movieHash><movieSize>200000</movieSize><subDownloadLink>http://s1.api.bsplayer-subtitles.com/sub.gz</subDownloadLink></item></data></return></Envelope>"#;
        assert_eq!(parse_bsplayer(xml, "abc", 200000).unwrap().len(), 1);
        assert!(parse_bsplayer(xml, "def", 200000).unwrap().is_empty());
        assert!(parse_bsplayer(xml, "abc", 300000).unwrap().is_empty());
        assert_eq!(
            parse_bsplayer(
                &xml.replace("<movieSize>200000</movieSize>", "<movieSize>0</movieSize>"),
                "abc",
                200000
            )
            .unwrap()
            .len(),
            1
        );
        assert!(!safe_subtitle_url("file:///etc/passwd"));
        assert!(!safe_subtitle_url(
            "http://bsplayer-subtitles.com.evil.example/sub"
        ));
    }

    #[test]
    fn parses_cinemeta_and_stremio_subtitles_with_url_allowlist() {
        let cinemeta = br#"{
            "metas": [
                {"id": "tt0087182", "name": "Dune", "releaseInfo": "1984"},
                {"id": "tt1160419", "name": "Dune", "releaseInfo": "2021"},
                {"id": "tt15239678", "name": "Dune: Part Two", "releaseInfo": "2024"}
            ]
        }"#;
        assert_eq!(
            parse_cinemeta_best_imdb(cinemeta, "Dune", Some(2021))
                .unwrap()
                .as_deref(),
            Some("tt1160419")
        );
        assert_eq!(
            parse_cinemeta_best_imdb(cinemeta, "Dune Part 2", Some(2024))
                .unwrap()
                .as_deref(),
            Some("tt15239678")
        );
        assert!(parse_cinemeta_best_imdb(b"not-json", "Dune", None).is_err());

        let stremio_json = br#"{
            "subtitles": [
                {
                    "id": "100",
                    "url": "https://subs5.strem.io/en/download/subencoding-utf8/src-api/file/100",
                    "lang": "eng",
                    "m": "i",
                    "subtitleFileName": "Dune.Part.Two.2024.1080p.WEB-DL-FLUX.srt",
                    "releaseGroup": "FLUX"
                },
                {
                    "id": "101",
                    "url": "https://subs5.strem.io/en/download/subencoding-utf8/src-api/file/101",
                    "lang": "eng",
                    "m": "h",
                    "subtitleFileName": "Dune.Part.Two.2024.1080p.WEB-DL-NTb.srt",
                    "releaseGroup": "NTb"
                },
                {
                    "id": "102",
                    "url": "https://evil.example/sub.srt",
                    "lang": "eng",
                    "subtitleFileName": "Evil.srt"
                },
                {
                    "id": "103",
                    "url": "https://subs5.strem.io/es/download/file/103",
                    "lang": "spa",
                    "subtitleFileName": "Dune.2024.ES.srt"
                }
            ]
        }"#;
        let preferred: HashSet<String> = ["eng".to_string()].into_iter().collect();
        let parsed = parse_stremio_subtitles(
            stremio_json,
            "Dune.Part.Two.2024.1080p.WEB-DL-NTb.mkv",
            None,
            None,
            &preferred,
        )
        .unwrap();
        let final_list = finalize_candidates(parsed);
        assert_eq!(final_list.len(), 2);
        // Hash match should rank first.
        assert_eq!(final_list[0].id, "stremio:101");
        assert_eq!(final_list[0].source, "OpenSubtitles · Hash match");
        assert_eq!(final_list[1].id, "stremio:100");

        assert!(safe_stremio_url("https://subs5.strem.io/en/download/1"));
        assert!(!safe_stremio_url("http://subs5.strem.io/en/download/1"));
        assert!(!safe_stremio_url("https://strem.io.evil.example/sub"));
        assert!(!safe_stremio_url("file:///etc/passwd"));
    }

    #[test]
    fn parses_manual_query_with_imdb_id_or_episode() {
        let ctx = SearchContext {
            is_series: true,
            season: Some(2),
            episode: Some(5),
            ..Default::default()
        };
        let parsed = parse_manual_query("tt0903747", &ctx);
        assert_eq!(parsed.direct_imdb.as_deref(), Some("tt0903747"));
        assert_eq!(parsed.explicit_se, None);
        assert_eq!(parsed.inherited_se, Some((2, 5)));

        let parsed = parse_manual_query("tt0903747 S01E03", &ctx);
        assert_eq!(parsed.direct_imdb.as_deref(), Some("tt0903747"));
        assert_eq!(parsed.explicit_se, Some((1, 3)));
        assert_eq!(parsed.inherited_se, Some((2, 5)));

        let parsed = parse_manual_query("Breaking Bad S01E03", &SearchContext::default());
        assert!(parsed.direct_imdb.is_none());
        assert_eq!(parsed.title, "Breaking Bad");
        assert!(parsed.year.is_none());
        assert_eq!(parsed.explicit_se, Some((1, 3)));
        assert_eq!(parsed.inherited_se, None);
    }
}
