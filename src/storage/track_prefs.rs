use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, write_atomic};

const STORE_VERSION: u32 = 1;
const MAX_FILES: usize = 2000;
const MAX_SCOPES: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackChoice {
    Off,
    External {
        path: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
    },
    Embedded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codec: Option<String>,
        #[serde(default)]
        forced: bool,
        #[serde(default)]
        ordinal_in_lang: usize,
        track_id: i64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeTrackPrefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<TrackChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<TrackChoice>,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TrackPrefsFile {
    version: u32,
    #[serde(default)]
    files: BTreeMap<String, ScopeTrackPrefs>,
    #[serde(default)]
    seasons: BTreeMap<String, ScopeTrackPrefs>,
    #[serde(default)]
    series: BTreeMap<String, ScopeTrackPrefs>,
    #[serde(default)]
    folders: BTreeMap<String, ScopeTrackPrefs>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackScope {
    pub file_id: u64,
    pub season_key: Option<String>,
    pub series_key: Option<String>,
    pub folder_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackMetadata {
    pub id: i64,
    pub lang: Option<String>,
    pub title: Option<String>,
    pub codec: Option<String>,
    pub forced: bool,
    pub external: bool,
    pub external_filename: Option<String>,
    pub ordinal_in_lang: usize,
}

impl TrackMetadata {
    pub fn to_choice(&self) -> TrackChoice {
        if self.external {
            if let Some(path) = self.external_filename.as_ref().filter(|p| !p.is_empty()) {
                return TrackChoice::External {
                    path: path.clone(),
                    title: self
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("Subtitle {}", self.id)),
                    lang: self.lang.clone(),
                };
            }
        }
        TrackChoice::Embedded {
            lang: self.lang.clone(),
            title: self.title.clone(),
            codec: self.codec.clone(),
            forced: self.forced,
            ordinal_in_lang: self.ordinal_in_lang,
            track_id: self.id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackMatch {
    None,
    Off,
    Select(i64),
    LoadExternal {
        path: PathBuf,
        title: String,
        lang: String,
    },
}

#[derive(Debug, Clone)]
pub struct TrackPrefsStore {
    path: PathBuf,
    data: TrackPrefsFile,
}

impl TrackPrefsStore {
    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("track_prefs.json");
        Self::load_from(path)
    }

    pub fn load_from(path: PathBuf) -> Result<Self> {
        let data = match std::fs::read(&path) {
            Ok(bytes) if bytes.is_empty() => TrackPrefsFile {
                version: STORE_VERSION,
                ..Default::default()
            },
            Ok(bytes) => match serde_json::from_slice::<TrackPrefsFile>(&bytes) {
                Ok(file) if file.version == STORE_VERSION => file,
                _ => TrackPrefsFile {
                    version: STORE_VERSION,
                    ..Default::default()
                },
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TrackPrefsFile {
                version: STORE_VERSION,
                ..Default::default()
            },
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, data })
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn record_audio(&mut self, scope: &TrackScope, choice: TrackChoice) -> Result<()> {
        let now = now_unix();
        let file_entry = self
            .data
            .files
            .entry(scope.file_id.to_string())
            .or_default();
        file_entry.audio = Some(choice.clone());
        file_entry.updated_at = now;

        if !matches!(choice, TrackChoice::External { .. }) {
            if let Some(key) = &scope.season_key {
                let entry = self.data.seasons.entry(key.clone()).or_default();
                entry.audio = Some(choice.clone());
                entry.updated_at = now;
            }
            if let Some(key) = &scope.series_key {
                let entry = self.data.series.entry(key.clone()).or_default();
                entry.audio = Some(choice.clone());
                entry.updated_at = now;
            }
            if let Some(key) = &scope.folder_key {
                let entry = self.data.folders.entry(key.clone()).or_default();
                entry.audio = Some(choice);
                entry.updated_at = now;
            }
        }
        self.prune();
        self.save()
    }

    pub fn record_subtitle(&mut self, scope: &TrackScope, choice: TrackChoice) -> Result<()> {
        let now = now_unix();
        let file_entry = self
            .data
            .files
            .entry(scope.file_id.to_string())
            .or_default();
        file_entry.subtitle = Some(choice.clone());
        file_entry.updated_at = now;

        // Downloaded external subtitle files are specific to a single video file.
        if !matches!(choice, TrackChoice::External { .. }) {
            if let Some(key) = &scope.season_key {
                let entry = self.data.seasons.entry(key.clone()).or_default();
                entry.subtitle = Some(choice.clone());
                entry.updated_at = now;
            }
            if let Some(key) = &scope.series_key {
                let entry = self.data.series.entry(key.clone()).or_default();
                entry.subtitle = Some(choice.clone());
                entry.updated_at = now;
            }
            if let Some(key) = &scope.folder_key {
                let entry = self.data.folders.entry(key.clone()).or_default();
                entry.subtitle = Some(choice);
                entry.updated_at = now;
            }
        }
        self.prune();
        self.save()
    }

    pub fn resolve_audio(&self, scope: &TrackScope, available: &[TrackMetadata]) -> TrackMatch {
        self.resolve(scope, available, |prefs| prefs.audio.as_ref())
    }

    pub fn resolve_subtitle(&self, scope: &TrackScope, available: &[TrackMetadata]) -> TrackMatch {
        self.resolve(scope, available, |prefs| prefs.subtitle.as_ref())
    }

    fn resolve(
        &self,
        scope: &TrackScope,
        available: &[TrackMetadata],
        pick: impl Fn(&ScopeTrackPrefs) -> Option<&TrackChoice>,
    ) -> TrackMatch {
        let candidates = [
            self.data.files.get(&scope.file_id.to_string()),
            scope
                .season_key
                .as_ref()
                .and_then(|k| self.data.seasons.get(k)),
            scope
                .series_key
                .as_ref()
                .and_then(|k| self.data.series.get(k)),
            scope
                .folder_key
                .as_ref()
                .and_then(|k| self.data.folders.get(k)),
        ];
        for prefs in candidates.into_iter().flatten() {
            let Some(choice) = pick(prefs) else {
                continue;
            };
            let matched = match_track(choice, available);
            if matched != TrackMatch::None {
                return matched;
            }
        }
        TrackMatch::None
    }

    pub fn clear(&mut self) -> Result<()> {
        self.data = TrackPrefsFile {
            version: STORE_VERSION,
            ..Default::default()
        };
        self.save()
    }

    fn prune(&mut self) {
        prune_map(&mut self.data.files, MAX_FILES);
        prune_map(&mut self.data.seasons, MAX_SCOPES);
        prune_map(&mut self.data.series, MAX_SCOPES);
        prune_map(&mut self.data.folders, MAX_SCOPES);
    }

    fn save(&self) -> Result<()> {
        write_atomic(&self.path, &self.data)
    }
}

fn prune_map(map: &mut BTreeMap<String, ScopeTrackPrefs>, limit: usize) {
    if map.len() <= limit {
        return;
    }
    let mut keys: Vec<(String, i64)> = map.iter().map(|(k, v)| (k.clone(), v.updated_at)).collect();
    keys.sort_by_key(|(_, ts)| *ts);
    let remove_count = map.len() - limit;
    for (key, _) in keys.into_iter().take(remove_count) {
        map.remove(&key);
    }
}

pub fn normalize_lang(raw: Option<&str>) -> Option<&'static str> {
    let code = raw?.trim().to_ascii_lowercase();
    if code.is_empty() || code == "und" || code == "unknown" {
        return None;
    }
    let base = code.split(['-', '_']).next().unwrap_or(&code);
    match base {
        "en" | "eng" | "english" => Some("eng"),
        "ja" | "jp" | "jpn" | "japanese" => Some("jpn"),
        "es" | "spa" | "spanish" => Some("spa"),
        "fr" | "fre" | "fra" | "french" => Some("fra"),
        "de" | "ger" | "deu" | "german" => Some("deu"),
        "pt" | "por" | "portuguese" => Some("por"),
        "it" | "ita" | "italian" => Some("ita"),
        "zh" | "chi" | "zho" | "chinese" => Some("zho"),
        "ko" | "kor" | "korean" => Some("kor"),
        "ru" | "rus" | "russian" => Some("rus"),
        "nl" | "dut" | "nld" | "dutch" => Some("nld"),
        "pl" | "pol" | "polish" => Some("pol"),
        "ar" | "ara" | "arabic" => Some("ara"),
        "tr" | "tur" | "turkish" => Some("tur"),
        "sv" | "swe" | "swedish" => Some("swe"),
        "no" | "nor" | "nob" | "nno" | "norwegian" => Some("nor"),
        "da" | "dan" | "danish" => Some("dan"),
        "fi" | "fin" | "finnish" => Some("fin"),
        "cs" | "cze" | "ces" | "czech" => Some("ces"),
        "el" | "gre" | "ell" | "greek" => Some("ell"),
        "he" | "heb" | "hebrew" => Some("heb"),
        "hi" | "hin" | "hindi" => Some("hin"),
        "id" | "ind" | "indonesian" => Some("ind"),
        "ro" | "rum" | "ron" | "romanian" => Some("ron"),
        "uk" | "ukr" | "ukrainian" => Some("ukr"),
        "vi" | "vie" | "vietnamese" => Some("vie"),
        "th" | "tha" | "thai" => Some("tha"),
        "hu" | "hun" | "hungarian" => Some("hun"),
        "bg" | "bul" | "bulgarian" => Some("bul"),
        "hr" | "hrv" | "croatian" => Some("hrv"),
        "sr" | "srp" | "serbian" => Some("srp"),
        "sk" | "slo" | "slk" | "slovak" => Some("slk"),
        "sl" | "slv" | "slovenian" => Some("slv"),
        "ms" | "may" | "msa" | "malay" => Some("msa"),
        _ => None,
    }
}

fn normalized_lang_key(raw: Option<&str>) -> Option<String> {
    if let Some(norm) = normalize_lang(raw) {
        return Some(norm.to_string());
    }
    raw.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "und" && s != "unknown")
}

fn normalized_title(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    let clean: String = s
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

pub fn assign_ordinals(tracks: &mut [TrackMetadata]) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for track in tracks.iter_mut() {
        let key = normalized_lang_key(track.lang.as_deref()).unwrap_or_default();
        let entry = counts.entry(key).or_insert(0);
        track.ordinal_in_lang = *entry;
        *entry += 1;
    }
}

pub fn match_track(choice: &TrackChoice, available: &[TrackMetadata]) -> TrackMatch {
    match choice {
        TrackChoice::Off => TrackMatch::Off,
        TrackChoice::External { path, title, lang } => {
            if let Some(existing) = available.iter().find(|t| {
                t.external
                    && t.external_filename
                        .as_deref()
                        .is_some_and(|p| p == path.as_str())
            }) {
                return TrackMatch::Select(existing.id);
            }
            let file_path = Path::new(path);
            if file_path.is_file() {
                TrackMatch::LoadExternal {
                    path: file_path.to_path_buf(),
                    title: title.clone(),
                    lang: lang.clone().unwrap_or_default(),
                }
            } else {
                TrackMatch::None
            }
        }
        TrackChoice::Embedded {
            lang,
            title,
            codec,
            forced,
            ordinal_in_lang,
            track_id,
        } => {
            let saved_lang = normalized_lang_key(lang.as_deref());
            let saved_raw_lang = lang
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let saved_title = normalized_title(title.as_deref());
            let saved_codec = codec
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());

            let mut best: Option<(i32, i64)> = None;
            for cand in available.iter().filter(|t| !t.external) {
                let cand_lang = normalized_lang_key(cand.lang.as_deref());
                let cand_raw_lang = cand
                    .lang
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());
                let cand_title = normalized_title(cand.title.as_deref());
                let cand_codec = cand
                    .codec
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());

                // Never cross-match two different known languages.
                if let (Some(sl), Some(cl)) = (&saved_lang, &cand_lang) {
                    if sl != cl {
                        continue;
                    }
                }

                let mut score: i32 = 0;
                let lang_matched = saved_lang.is_some() && saved_lang == cand_lang;
                if lang_matched {
                    score += 200;
                    if saved_raw_lang.is_some() && saved_raw_lang == cand_raw_lang {
                        score += 20;
                    }
                }

                let title_matched = saved_title.is_some() && saved_title == cand_title;
                if title_matched {
                    score += 1000;
                }

                // If saved had a language but candidate has no language tag, only match
                // if the title explicitly matches (or identical track_id + codec fallback).
                if saved_lang.is_some() && cand_lang.is_none() && !title_matched {
                    if cand.id == *track_id && saved_codec.is_some() && saved_codec == cand_codec {
                        score += 150;
                    } else {
                        continue;
                    }
                }

                // If saved had no language tag but candidate is language-tagged, require an
                // explicit title match so an untagged track never overrides `alang`/`slang`.
                if saved_lang.is_none() && cand_lang.is_some() && !title_matched {
                    continue;
                }

                // When neither track has a language, match by title or identical track layout.
                if saved_lang.is_none() && cand_lang.is_none() && !title_matched {
                    if cand.id == *track_id {
                        score += 150;
                    } else {
                        continue;
                    }
                }

                if cand.forced == *forced {
                    score += 100;
                }
                if saved_codec.is_some() && saved_codec == cand_codec {
                    score += 50;
                }
                if cand.ordinal_in_lang == *ordinal_in_lang {
                    score += 40;
                }
                if cand.id == *track_id {
                    score += 30;
                }

                if score >= 150
                    && best.is_none_or(|(best_score, best_id)| {
                        score > best_score || (score == best_score && cand.id < best_id)
                    })
                {
                    best = Some((score, cand.id));
                }
            }

            best.map_or(TrackMatch::None, |(_, id)| TrackMatch::Select(id))
        }
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(
        id: i64,
        lang: Option<&str>,
        title: Option<&str>,
        codec: &str,
        forced: bool,
    ) -> TrackMetadata {
        TrackMetadata {
            id,
            lang: lang.map(str::to_string),
            title: title.map(str::to_string),
            codec: Some(codec.to_string()),
            forced,
            external: false,
            external_filename: None,
            ordinal_in_lang: 0,
        }
    }

    #[test]
    fn anime_season_remembers_full_subs_and_japanese_audio_even_if_ids_shift() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TrackPrefsStore::load_from(dir.path().join("track_prefs.json")).unwrap();

        let mut ep1_subs = vec![
            sub(1, Some("eng"), Some("Signs & Songs"), "ass", true),
            sub(2, Some("eng"), Some("Full Subtitles"), "ass", false),
            sub(3, Some("eng"), Some("Honorifics"), "ass", false),
        ];
        assign_ordinals(&mut ep1_subs);

        let mut ep1_audio = vec![
            sub(1, Some("eng"), Some("English Dub"), "flac", false),
            sub(2, Some("jpn"), Some("Japanese"), "flac", false),
        ];
        assign_ordinals(&mut ep1_audio);

        let ep1_scope = TrackScope {
            file_id: 1001,
            season_key: Some("tmdb:99:s1".into()),
            series_key: Some("tmdb:99".into()),
            folder_key: Some("500".into()),
        };
        store
            .record_subtitle(&ep1_scope, ep1_subs[1].to_choice())
            .unwrap();
        store
            .record_audio(&ep1_scope, ep1_audio[1].to_choice())
            .unwrap();

        // Episode 2 has an extra commentary track shifting IDs by +1.
        let mut ep2_subs = vec![
            sub(1, Some("eng"), Some("Commentary"), "ass", false),
            sub(2, Some("eng"), Some("Signs & Songs"), "ass", true),
            sub(3, Some("eng"), Some("Full Subtitles"), "ass", false),
        ];
        assign_ordinals(&mut ep2_subs);
        let mut ep2_audio = vec![
            sub(1, Some("eng"), Some("English"), "flac", false),
            sub(2, Some("eng"), Some("Commentary"), "aac", false),
            sub(3, Some("ja"), Some("Japanese"), "flac", false),
        ];
        assign_ordinals(&mut ep2_audio);

        let ep2_scope = TrackScope {
            file_id: 1002,
            season_key: Some("tmdb:99:s1".into()),
            series_key: Some("tmdb:99".into()),
            folder_key: Some("500".into()),
        };
        assert_eq!(
            store.resolve_subtitle(&ep2_scope, &ep2_subs),
            TrackMatch::Select(3)
        );
        assert_eq!(
            store.resolve_audio(&ep2_scope, &ep2_audio),
            TrackMatch::Select(3)
        );
    }

    #[test]
    fn untitled_tracks_match_by_ordinal_in_lang_and_forced_flag() {
        let mut ep1 = vec![
            sub(1, Some("eng"), None, "ass", true),
            sub(2, Some("eng"), None, "ass", false),
        ];
        assign_ordinals(&mut ep1);
        let choice = ep1[1].to_choice();

        let mut ep2 = vec![
            sub(1, Some("eng"), None, "ass", true),
            sub(2, Some("eng"), None, "ass", false),
        ];
        assign_ordinals(&mut ep2);
        assert_eq!(match_track(&choice, &ep2), TrackMatch::Select(2));
    }

    #[test]
    fn external_subtitle_stays_per_file_and_does_not_leak_to_next_episode() {
        let dir = tempfile::tempdir().unwrap();
        let sub_file = dir.path().join("ep1.srt");
        std::fs::write(&sub_file, "1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();

        let mut store = TrackPrefsStore::load_from(dir.path().join("track_prefs.json")).unwrap();
        let ep1 = TrackScope {
            file_id: 10,
            season_key: Some("tmdb:1:s1".into()),
            series_key: Some("tmdb:1".into()),
            folder_key: Some("77".into()),
        };
        let ep2 = TrackScope {
            file_id: 11,
            season_key: Some("tmdb:1:s1".into()),
            series_key: Some("tmdb:1".into()),
            folder_key: Some("77".into()),
        };
        store
            .record_subtitle(
                &ep1,
                TrackChoice::External {
                    path: sub_file.to_string_lossy().into_owned(),
                    title: "Downloaded".into(),
                    lang: Some("eng".into()),
                },
            )
            .unwrap();
        assert!(matches!(
            store.resolve_subtitle(&ep1, &[]),
            TrackMatch::LoadExternal { .. }
        ));
        assert_eq!(store.resolve_subtitle(&ep2, &[]), TrackMatch::None);
    }

    #[test]
    fn explicit_off_is_remembered_and_never_cross_matches_wrong_language() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TrackPrefsStore::load_from(dir.path().join("track_prefs.json")).unwrap();
        let scope = TrackScope {
            file_id: 5,
            folder_key: Some("99".into()),
            ..Default::default()
        };
        store.record_subtitle(&scope, TrackChoice::Off).unwrap();
        let ep2 = TrackScope {
            file_id: 6,
            folder_key: Some("99".into()),
            ..Default::default()
        };
        assert_eq!(
            store.resolve_subtitle(&ep2, &[sub(1, Some("eng"), None, "srt", false)]),
            TrackMatch::Off
        );

        let jp_choice = sub(1, Some("jpn"), Some("Japanese"), "aac", false).to_choice();
        assert_eq!(
            match_track(
                &jp_choice,
                &[sub(1, Some("fre"), Some("French"), "aac", false)]
            ),
            TrackMatch::None
        );
    }

    #[test]
    fn untagged_saved_track_does_not_match_language_tagged_track_without_title_match() {
        let untagged = sub(1, None, None, "ass", false).to_choice();
        let tagged = [
            sub(1, Some("eng"), Some("English"), "ass", false),
            sub(2, Some("jpn"), Some("Japanese"), "ass", false),
        ];
        assert_eq!(match_track(&untagged, &tagged), TrackMatch::None);

        // With an explicit matching title, it still matches.
        let untagged_named = sub(1, None, Some("Signs & Songs"), "ass", false).to_choice();
        let tagged_named = [sub(2, Some("eng"), Some("Signs & Songs"), "ass", false)];
        assert_eq!(
            match_track(&untagged_named, &tagged_named),
            TrackMatch::Select(2)
        );
    }
}
