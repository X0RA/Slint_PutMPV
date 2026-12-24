#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

use crate::metadata::tmdb::DiscoverBrowseQuery;
use crate::storage::config::ConfigStore;

const BASE_URL: &str = "https://api.mdblist.com";

#[derive(Debug, Clone)]
pub struct MDBListAPI {
    http: Client,
    cfg: Arc<ConfigStore>,
}

#[derive(Debug, Deserialize)]
struct MdbListUserResponse {
    #[serde(default)]
    error: String,
    #[serde(default)]
    api_requests: Option<u64>,
    #[serde(default)]
    api_requests_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MdbListRating {
    pub source: String,
    pub label: String,
    pub short_label: String,
    pub value: String,
    pub scale: String,
    pub score_100: i32,
    pub votes: u64,
    pub url: String,
    /// Visual tone: 0=neutral, 1=accent(mdblist/trakt), 2=gold(imdb), 3=green(fresh/high), 4=warn(mid), 5=red(rotten/low)
    pub tone: i32,
}

#[derive(Debug, Clone, Default)]
pub struct MdbListBrowseEntry {
    pub tmdb_id: i32,
    pub imdb_id: String,
    pub trakt_id: i32,
    pub title: String,
    pub is_tv: bool,
    pub year: i32,
    pub release_date: String,
    pub released_digital: String,
    pub poster_path: String,
    pub backdrop_path: String,
    pub overview: String,
    pub genres: Vec<String>,
    pub runtime: i32,
    pub certification: String,
    pub score: i32,
    pub score_average: f64,
    pub ratings: Vec<MdbListRating>,
}

#[derive(Debug, Clone, Default)]
pub struct MdbListBrowsePage {
    pub entries: Vec<MdbListBrowseEntry>,
    pub next_cursor: Option<String>,
    pub official_list: bool,
    pub has_more: bool,
    pub total_results: i32,
}

#[derive(Debug, Clone, Default)]
pub struct MdbListMediaDetail {
    pub tmdb_id: i32,
    pub imdb_id: String,
    pub trakt_id: i32,
    pub tvdb_id: i32,
    pub mal_id: i32,
    pub title: String,
    pub tagline: String,
    pub is_tv: bool,
    pub year: i32,
    pub release_date: String,
    pub released_digital: String,
    pub runtime: i32,
    pub status: String,
    pub certification: String,
    pub age_rating: String,
    pub language: String,
    pub country: String,
    pub overview: String,
    pub poster_path: String,
    pub backdrop_path: String,
    pub trailer_url: String,
    pub awards: String,
    pub budget: String,
    pub revenue: String,
    pub genres: Vec<String>,
    pub streams: Vec<String>,
    pub keywords: Vec<String>,
    pub seasons_count: i32,
    pub episodes_count: i32,
    pub network: String,
    pub studio: String,
    pub last_episode: String,
    pub next_episode: String,
    pub score: i32,
    pub score_average: f64,
    pub ratings: Vec<MdbListRating>,
}

impl MDBListAPI {
    pub fn new(cfg: Arc<ConfigStore>) -> Self {
        let http = Client::builder()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(25))
            .user_agent("PutMPV/1.0")
            .build()
            .expect("reqwest client build");
        Self { http, cfg }
    }

    pub fn effective_api_key(&self) -> Result<String> {
        let local = self.cfg.mdblist_local_key();
        let putio = self.cfg.mdblist_putio_key();
        let has_local = !local.trim().is_empty();
        let has_putio = !putio.trim().is_empty();
        match (has_local, has_putio, self.cfg.mdblist_source().as_str()) {
            (false, false, _) => Err(anyhow!("no MDBList API key configured")),
            (true, false, _) => Ok(local.trim().to_string()),
            (false, true, _) => Ok(putio.trim().to_string()),
            (true, true, "putio") => Ok(putio.trim().to_string()),
            (true, true, _) => Ok(local.trim().to_string()),
        }
    }

    pub fn active_key_source_label(&self) -> Option<&'static str> {
        let local = self.cfg.mdblist_local_key();
        let putio = self.cfg.mdblist_putio_key();
        let has_local = !local.trim().is_empty();
        let has_putio = !putio.trim().is_empty();
        match (has_local, has_putio, self.cfg.mdblist_source().as_str()) {
            (false, false, _) => None,
            (true, false, _) => Some("Local key"),
            (false, true, _) => Some("Put.io shared key"),
            (true, true, "putio") => Some("Put.io shared key"),
            (true, true, _) => Some("Local key"),
        }
    }

    pub async fn test_api_key(&self) -> Result<String> {
        let source = self
            .active_key_source_label()
            .ok_or_else(|| anyhow!("No MDBList API key configured"))?;
        let key = self.effective_api_key()?;
        let body = self.get_text("/user/", &[("apikey", key)]).await?;
        let parsed: MdbListUserResponse =
            serde_json::from_str(&body).map_err(|e| anyhow!("Unexpected MDBList response: {e}"))?;
        if !parsed.error.trim().is_empty() {
            return Err(anyhow!("{}", parsed.error.trim()));
        }
        Ok(format_test_success(source, &parsed))
    }

    pub async fn search_media(
        &self,
        query: &str,
        is_tv: bool,
        year: i32,
    ) -> Result<MdbListBrowsePage> {
        let key = self.effective_api_key()?;
        let media_type = if is_tv { "show" } else { "movie" };
        let mut params = vec![
            ("apikey", key),
            ("query", query.trim().to_string()),
            ("limit", "24".to_string()),
        ];
        if year > 0 {
            params.push(("year", year.to_string()));
        }
        let body = self
            .get_text(&format!("/search/{media_type}"), &params)
            .await?;
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("Unexpected MDBList search response: {e}"))?;
        check_error_field(&val)?;
        let mut page = parse_search_page(&val, is_tv);

        // Batch-hydrate search results so posters, genres, descriptions, and ALL ratings are present.
        let ids: Vec<i32> = page
            .entries
            .iter()
            .filter(|e| e.tmdb_id > 0 && (e.poster_path.is_empty() || e.ratings.is_empty()))
            .map(|e| e.tmdb_id)
            .take(24)
            .collect();
        if !ids.is_empty() {
            if let Ok(hydrated) = self.batch_tmdb_info(&ids, is_tv).await {
                let by_id: HashMap<i32, MdbListBrowseEntry> =
                    hydrated.into_iter().map(|e| (e.tmdb_id, e)).collect();
                for entry in &mut page.entries {
                    if let Some(full) = by_id.get(&entry.tmdb_id) {
                        merge_browse_entry(entry, full);
                    }
                }
            }
        }
        Ok(page)
    }

    pub async fn discover_browse(
        &self,
        query: &DiscoverBrowseQuery,
        cursor: Option<&str>,
        official_list: bool,
    ) -> Result<MdbListBrowsePage> {
        let search = query.search.trim();
        if !search.is_empty() {
            return self.search_media(search, query.is_tv, query.year).await;
        }

        let (path, mut params) = browse_request(query, cursor, official_list);
        params.push(("apikey", self.effective_api_key()?));
        let body = self.get_text(&path, &params).await?;
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("Unexpected MDBList catalog response: {e}"))?;
        check_error_field(&val)?;
        Ok(MdbListBrowsePage {
            official_list,
            ..parse_catalog_page(&val, query.is_tv)
        })
    }

    /// The plan's allowance of distinct catalog filter and sort combinations is used up.
    pub fn is_catalog_limit(err: &anyhow::Error) -> bool {
        err.to_string()
            .to_ascii_lowercase()
            .contains("catalog query limit")
    }

    pub async fn batch_tmdb_info(
        &self,
        ids: &[i32],
        is_tv: bool,
    ) -> Result<Vec<MdbListBrowseEntry>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let key = self.effective_api_key()?;
        let media_type = if is_tv { "show" } else { "movie" };
        let resp = self
            .http
            .post(format!("{BASE_URL}/tmdb/{media_type}/"))
            .query(&[("apikey", key.as_str())])
            .header("accept", "application/json")
            .json(&serde_json::json!({ "ids": ids }))
            .send()
            .await
            // The request URL carries the API key; keep it out of error messages.
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &body));
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("Unexpected MDBList batch response: {e}"))?;
        let Some(arr) = val.as_array() else {
            return Ok(Vec::new());
        };
        Ok(arr
            .iter()
            .filter_map(|item| parse_browse_item(item, is_tv))
            .collect())
    }

    pub async fn get_media_detail(&self, tmdb_id: i32, is_tv: bool) -> Result<MdbListMediaDetail> {
        let key = self.effective_api_key()?;
        let media_type = if is_tv { "show" } else { "movie" };
        let params = vec![
            ("apikey", key),
            ("append_to_response", "keyword,extra".to_string()),
        ];
        let body = self
            .get_text(&format!("/tmdb/{media_type}/{tmdb_id}/"), &params)
            .await?;
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("Unexpected MDBList detail response: {e}"))?;
        check_error_field(&val)?;
        Ok(parse_media_detail(&val, tmdb_id, is_tv))
    }

    async fn get_text(&self, path: &str, params: &[(&str, String)]) -> Result<String> {
        let resp = self
            .http
            .get(format!("{BASE_URL}{path}"))
            .query(params)
            .header("accept", "application/json")
            .send()
            .await
            // The request URL carries the API key; keep it out of error messages.
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(parse_http_error(status.as_u16(), &body));
        }
        Ok(body)
    }
}

fn browse_request(
    query: &DiscoverBrowseQuery,
    cursor: Option<&str>,
    official: bool,
) -> (String, Vec<(&'static str, String)>) {
    let media = if query.is_tv { "show" } else { "movie" };
    let upcoming = query.decade < 0;
    let (sort, order) = map_sort_to_mdblist(&query.sort, upcoming);
    let mut params = vec![
        (
            "append_to_response",
            "poster,ratings_all,description,genres".to_string(),
        ),
        ("limit", "24".to_string()),
        ("sort", sort.to_string()),
    ];
    if let Some(cursor) = cursor {
        params.push(("cursor", cursor.to_string()));
    }
    if let Some(genre) = tmdb_genre_id_to_mdblist_slug(query.genre_id) {
        params.push((
            if official { "filter_genre" } else { "genre" },
            genre.to_string(),
        ));
    }
    if upcoming {
        params.push(("released_from", today_iso_utc()));
    } else if query.year > 0 || query.decade >= 1870 {
        let (start, end) = if query.year > 0 {
            (query.year, query.year)
        } else {
            (query.decade, query.decade + 9)
        };
        if official {
            params.push(("released_from", format!("{start}-01-01")));
            params.push(("released_to", format!("{end}-12-31")));
        } else {
            params.push(("year_min", start.to_string()));
            params.push(("year_max", end.to_string()));
        }
    }
    let path = if official {
        // List order is relative to the field's natural direction (highest score first).
        let natural = if sort == "title" { "asc" } else { "desc" };
        params.push((
            "order",
            if order == natural { "asc" } else { "desc" }.to_string(),
        ));
        params.push(("mediatype", media.to_string()));
        let slug = if upcoming {
            "anticipated"
        } else if query.sort == "mdb-imdb-pop" {
            "moviemeter"
        } else {
            "popular"
        };
        format!("/lists/official/{slug}/items")
    } else {
        params.push(("sort_order", order.to_string()));
        format!("/catalog/{media}")
    };
    (path, params)
}

fn parse_http_error(code: u16, body: &str) -> anyhow::Error {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        let err = json_str(&val, &["error"]);
        let detail = json_str(&val, &["detail"]);
        if !err.is_empty() && !detail.is_empty() {
            return anyhow!("{err} {detail}");
        }
        if !err.is_empty() {
            return anyhow!("{err}");
        }
    }
    anyhow!("MDBList returned HTTP {code}")
}

fn check_error_field(val: &Value) -> Result<()> {
    if let Some(err) = val.get("error").and_then(Value::as_str) {
        if !err.trim().is_empty() {
            let detail = json_str(val, &["detail"]);
            if !detail.is_empty() {
                return Err(anyhow!("{} {}", err.trim(), detail));
            }
            return Err(anyhow!("{}", err.trim()));
        }
    }
    Ok(())
}

fn format_test_success(source: &str, user: &MdbListUserResponse) -> String {
    match (user.api_requests_count, user.api_requests) {
        (Some(used), Some(limit)) if limit > 0 => {
            format!("{source} is valid and working ({used}/{limit} daily requests used).")
        }
        _ => format!("{source} is valid and working."),
    }
}

fn today_iso_utc() -> String {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(20_000);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn tmdb_genre_id_to_mdblist_slug(genre_id: i32) -> Option<&'static str> {
    match genre_id {
        28 => Some("action"),
        12 => Some("adventure"),
        16 => Some("animation"),
        35 => Some("comedy"),
        80 => Some("crime"),
        99 => Some("documentary"),
        18 => Some("drama"),
        10751 => Some("family"),
        14 => Some("fantasy"),
        36 => Some("history"),
        27 => Some("horror"),
        10402 => Some("music"),
        9648 => Some("mystery"),
        10749 => Some("romance"),
        878 => Some("science-fiction"),
        53 => Some("thriller"),
        10770 => Some("tv-movie"),
        10752 => Some("war"),
        37 => Some("western"),
        _ => None,
    }
}

fn map_sort_to_mdblist(sort: &str, upcoming: bool) -> (&'static str, &'static str) {
    match sort {
        "name" => ("title", "asc"),
        "date-new" => ("released", "desc"),
        "date-old" => ("released", "asc"),
        "mdb-digital" => ("releasedigital", "desc"),
        "mdb-score" | "rate-high" => ("score", "desc"),
        "rate-low" => ("score", "asc"),
        "mdb-avg" => ("score_average", "desc"),
        "mdb-imdb" => ("imdbrating", "desc"),
        "mdb-imdb-votes" => ("imdbvotes", "desc"),
        "mdb-imdb-pop" => ("imdbpopular", "desc"),
        "mdb-rt" => ("rtomatoes", "desc"),
        "mdb-rt-aud" => ("rtaudience", "desc"),
        "mdb-meta" => ("metacritic", "desc"),
        "mdb-lb" => ("letterrating", "desc"),
        _ if upcoming => ("released", "asc"),
        _ => ("tmdbpopular", "desc"),
    }
}

fn normalize_tmdb_image_path(raw: String) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Convert TMDB CDN URLs (e.g. `https://image.tmdb.org/t/p/w200/abc.jpg` or `/original/abc.jpg`)
    // back to relative `/abc.jpg` so PutMPV's local w342/w1280 image cache fetches crisp, sized images.
    if let Some(rest) = trimmed.strip_prefix("https://image.tmdb.org/t/p/") {
        if let Some(slash) = rest.find('/') {
            let file_path = &rest[slash..];
            if file_path.len() > 1 {
                return file_path.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn format_money(amount: u64) -> String {
    if amount == 0 {
        return String::new();
    }
    if amount >= 1_000_000_000 {
        format!("${:.2}B", amount as f64 / 1_000_000_000.0)
    } else if amount >= 1_000_000 {
        format!("${:.0}M", amount as f64 / 1_000_000.0)
    } else if amount >= 1_000 {
        format!("${:.0}K", amount as f64 / 1_000.0)
    } else {
        format!("${amount}")
    }
}

fn json_i32(v: &Value, keys: &[&str]) -> i32 {
    for &k in keys {
        if let Some(val) = v.get(k) {
            if let Some(n) = val.as_i64() {
                return n as i32;
            }
            if let Some(n) = val.as_f64() {
                return n.round() as i32;
            }
            if let Some(s) = val.as_str() {
                if let Ok(n) = s.trim().parse::<i32>() {
                    return n;
                }
            }
        }
    }
    0
}

fn json_u64(v: &Value, keys: &[&str]) -> u64 {
    for &k in keys {
        if let Some(val) = v.get(k) {
            if let Some(n) = val.as_u64() {
                return n;
            }
            if let Some(n) = val.as_i64().filter(|&x| x > 0) {
                return n as u64;
            }
            if let Some(s) = val.as_str() {
                if let Ok(n) = s.trim().replace(',', "").parse::<u64>() {
                    return n;
                }
            }
        }
    }
    0
}

fn json_f64(v: &Value, keys: &[&str]) -> f64 {
    for &k in keys {
        if let Some(val) = v.get(k) {
            if let Some(n) = val.as_f64() {
                return n;
            }
            if let Some(s) = val.as_str() {
                if let Ok(n) = s.trim().parse::<f64>() {
                    return n;
                }
            }
        }
    }
    0.0
}

fn json_str(v: &Value, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(s) = v.get(k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

/// Prefer nested `ids.{nested_keys}` first (since `POST /tmdb/*` puts MDBList's internal DB row id
/// in top-level `"id"` while the real TMDB id is in `"ids": {"tmdb": ...}`), then explicit direct keys.
fn extract_id_i32(v: &Value, nested_keys: &[&str], direct_keys: &[&str]) -> i32 {
    if let Some(ids) = v.get("ids") {
        let nested = json_i32(ids, nested_keys);
        if nested > 0 {
            return nested;
        }
    }
    json_i32(v, direct_keys)
}

fn extract_id_str(v: &Value, nested_keys: &[&str], direct_keys: &[&str]) -> String {
    if let Some(ids) = v.get("ids") {
        let nested = json_str(ids, nested_keys);
        if !nested.is_empty() {
            return nested;
        }
    }
    json_str(v, direct_keys)
}

fn is_internal_keyword(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "belongs-to-collection"
            | "4k-blu-ray"
            | "2k-blu-ray"
            | "blu-ray"
            | "has-trailer"
            | "has-backdrop"
            | "has-poster"
            | "has-logo"
            | "aftercreditsstinger"
            | "duringcreditsstinger"
    )
}

fn extract_string_list(v: &Value, key: &str, name_keys: &[&str]) -> Vec<String> {
    let Some(arr) = v.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in arr {
        let name = if let Some(s) = item.as_str() {
            s.trim().to_string()
        } else {
            json_str(item, name_keys)
        };
        if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
            out.push(title_case_if_lower(&name));
        }
    }
    out
}

fn title_case_if_lower(s: &str) -> String {
    if s.chars().any(|c| c.is_ascii_uppercase()) {
        return s.to_string();
    }
    s.split(['-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_rating_url(source: &str, raw: &str, is_tv: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    if source == "rogerebert" {
        let slug = trimmed.trim_start_matches('/');
        if slug.starts_with("reviews/") {
            return format!("https://www.rogerebert.com/{slug}");
        }
        return format!("https://www.rogerebert.com/reviews/{slug}");
    }
    if trimmed.starts_with('/') {
        if matches!(source, "metacritic" | "metacriticuser") {
            if trimmed.starts_with("/movie/") || trimmed.starts_with("/tv/") {
                return format!("https://www.metacritic.com{trimmed}");
            }
            let kind = if is_tv { "tv" } else { "movie" };
            return format!("https://www.metacritic.com/{kind}{trimmed}");
        }
        let base = match source {
            "tomatoes" | "tomatoesaudience" | "rt_critic" | "rt_audience" | "popcorn"
            | "tomatometer" => "https://www.rottentomatoes.com",
            "letterboxd" => "https://letterboxd.com",
            "imdb" => "https://www.imdb.com",
            "tmdb" => "https://www.themoviedb.org",
            "trakt" => "https://trakt.tv",
            "myanimelist" | "mal" => "https://myanimelist.net",
            "anilist" => "https://anilist.co",
            _ => return String::new(),
        };
        return format!("{base}{trimmed}");
    }
    String::new()
}

fn build_rating_entry(
    raw_source: &str,
    raw_value: Option<f64>,
    raw_score: Option<f64>,
    votes: u64,
    url: &str,
    fresh: Option<bool>,
    is_tv: bool,
) -> Option<MdbListRating> {
    let key = raw_source.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let val = raw_value.or(raw_score)?;
    if val <= 0.0 {
        return None;
    }

    let score_100 = raw_score
        .map(|s| s.round() as i32)
        .unwrap_or_else(|| match key.as_str() {
            "imdb" | "myanimelist" | "mal" => (val * 10.0).round() as i32,
            "tmdb" => {
                if val <= 10.0 {
                    (val * 10.0).round() as i32
                } else {
                    val.round() as i32
                }
            }
            "letterboxd" => (val * if val > 5.0 { 10.0 } else { 20.0 }).round() as i32,
            "rogerebert" => (val * 25.0).round() as i32,
            "metacriticuser" => {
                if val <= 10.0 {
                    (val * 10.0).round() as i32
                } else {
                    val.round() as i32
                }
            }
            _ => val.round() as i32,
        })
        .clamp(0, 100);

    let (canonical, label, short_label, value, scale, tone) = match key.as_str() {
        "mdblist" | "score" => (
            "mdblist",
            "MDBList".to_string(),
            "MDB".to_string(),
            format!("{}%", score_100),
            String::new(),
            1,
        ),
        "imdb" => {
            let ten = if val > 10.0 { val / 10.0 } else { val };
            (
                "imdb",
                "IMDb".to_string(),
                "IMDb".to_string(),
                format!("{ten:.1}"),
                "/10".to_string(),
                2,
            )
        }
        "tmdb" => {
            let ten = if val > 10.0 { val / 10.0 } else { val };
            (
                "tmdb",
                "TMDb".to_string(),
                "TMDb".to_string(),
                format!("{ten:.1}"),
                "/10".to_string(),
                0,
            )
        }
        "tomatoes" | "rt_critic" | "tomatometer" | "rtomatoes" => {
            let pct = val.round() as i32;
            let is_fresh = fresh.unwrap_or(pct >= 60);
            (
                "tomatoes",
                "Rotten Tomatoes".to_string(),
                "RT".to_string(),
                format!("{pct}%"),
                String::new(),
                if is_fresh { 3 } else { 5 },
            )
        }
        "tomatoesaudience" | "popcorn" | "rt_audience" | "rtaudience" => {
            let pct = val.round() as i32;
            (
                "tomatoesaudience",
                "RT Audience".to_string(),
                "Aud".to_string(),
                format!("{pct}%"),
                String::new(),
                if pct >= 60 { 3 } else { 5 },
            )
        }
        "metacritic" => {
            let mc = val.round() as i32;
            let tone = if mc >= 61 {
                3
            } else if mc >= 40 {
                4
            } else {
                5
            };
            (
                "metacritic",
                "Metacritic".to_string(),
                "MC".to_string(),
                format!("{mc}"),
                "/100".to_string(),
                tone,
            )
        }
        "metacriticuser" => {
            let ten = if val > 10.0 { val / 10.0 } else { val };
            let tone = if ten >= 6.1 {
                3
            } else if ten >= 4.0 {
                4
            } else {
                5
            };
            (
                "metacriticuser",
                "Metacritic User".to_string(),
                "MC User".to_string(),
                format!("{ten:.1}"),
                "/10".to_string(),
                tone,
            )
        }
        "letterboxd" | "letterrating" => {
            // MDBList sends this out of 10, and out of 100 as the score.
            let five = match raw_score {
                Some(score) => score / 20.0,
                None if val > 10.0 => val / 20.0,
                None if val > 5.0 => val / 2.0,
                None => val,
            };
            (
                "letterboxd",
                "Letterboxd".to_string(),
                "LB".to_string(),
                format!("{five:.1}"),
                "/5".to_string(),
                3,
            )
        }
        "trakt" => {
            let pct = if val <= 10.0 {
                (val * 10.0).round() as i32
            } else {
                val.round() as i32
            };
            (
                "trakt",
                "Trakt".to_string(),
                "Trakt".to_string(),
                format!("{pct}%"),
                String::new(),
                1,
            )
        }
        "rogerebert" => {
            let four = if val > 4.0 { val / 25.0 } else { val };
            (
                "rogerebert",
                "Roger Ebert".to_string(),
                "Ebert".to_string(),
                format!("{four:.1}"),
                "/4".to_string(),
                2,
            )
        }
        "myanimelist" | "mal" => {
            let ten = if val > 10.0 { val / 10.0 } else { val };
            (
                "myanimelist",
                "MyAnimeList".to_string(),
                "MAL".to_string(),
                format!("{ten:.2}"),
                "/10".to_string(),
                1,
            )
        }
        "anilist" => {
            let pct = val.round() as i32;
            (
                "anilist",
                "AniList".to_string(),
                "AniList".to_string(),
                format!("{pct}%"),
                String::new(),
                1,
            )
        }
        other => {
            let nice = title_case_if_lower(other);
            let value_str = if (val.fract()).abs() < 0.01 {
                format!("{}", val.round() as i32)
            } else {
                format!("{val:.1}")
            };
            (other, nice.clone(), nice, value_str, String::new(), 0)
        }
    };

    Some(MdbListRating {
        source: canonical.to_string(),
        label,
        short_label,
        value,
        scale,
        score_100,
        votes,
        url: normalize_rating_url(canonical, url, is_tv),
        tone,
    })
}

fn rating_priority(source: &str) -> u8 {
    match source {
        "mdblist" => 0,
        "imdb" => 1,
        "tomatoes" => 2,
        "tomatoesaudience" => 3,
        "metacritic" => 4,
        "letterboxd" => 5,
        "tmdb" => 6,
        "trakt" => 7,
        "rogerebert" => 8,
        "myanimelist" => 9,
        "anilist" => 10,
        "metacriticuser" => 11,
        _ => 20,
    }
}

fn parse_ratings(v: &Value, top_score: i32, is_tv: bool) -> Vec<MdbListRating> {
    let mut ratings: Vec<MdbListRating> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(raw) = v.get("ratings") {
        if let Some(arr) = raw.as_array() {
            for r in arr {
                let source = json_str(r, &["source", "name"]);
                let val = r
                    .get("value")
                    .and_then(|x| x.as_f64().or_else(|| x.as_str()?.parse().ok()));
                let sc = r
                    .get("score")
                    .and_then(|x| x.as_f64().or_else(|| x.as_str()?.parse().ok()));
                let votes = json_u64(r, &["votes", "count"]);
                let url = json_str(r, &["url"]);
                let fresh = r
                    .get("fresh")
                    .and_then(|f| f.as_bool().or_else(|| f.as_i64().map(|n| n != 0)));
                if let Some(entry) = build_rating_entry(&source, val, sc, votes, &url, fresh, is_tv)
                {
                    if seen.insert(entry.source.clone()) {
                        ratings.push(entry);
                    }
                }
            }
        } else if let Some(obj) = raw.as_object() {
            for (k, val) in obj {
                let (num, sc, votes, url) = if let Some(inner) = val.as_object() {
                    let inner_val = Value::Object(inner.clone());
                    let n = inner_val
                        .get("value")
                        .and_then(|x| x.as_f64().or_else(|| x.as_str()?.parse().ok()));
                    let s = inner_val
                        .get("score")
                        .and_then(|x| x.as_f64().or_else(|| x.as_str()?.parse().ok()));
                    let vt = json_u64(&inner_val, &["votes", "count"]);
                    let u = json_str(&inner_val, &["url"]);
                    (n, s, vt, u)
                } else {
                    let n = val.as_f64().or_else(|| val.as_str()?.parse().ok());
                    (n, None, 0, String::new())
                };
                if let Some(entry) = build_rating_entry(k, num, sc, votes, &url, None, is_tv) {
                    if seen.insert(entry.source.clone()) {
                        ratings.push(entry);
                    }
                }
            }
        }
    }

    if top_score > 0 && seen.insert("mdblist".to_string()) {
        if let Some(mdb) = build_rating_entry(
            "mdblist",
            Some(top_score as f64),
            Some(top_score as f64),
            0,
            "",
            None,
            is_tv,
        ) {
            ratings.push(mdb);
        }
    }

    ratings.sort_by_key(|r| rating_priority(&r.source));
    ratings
}

fn parse_browse_item(v: &Value, default_is_tv: bool) -> Option<MdbListBrowseEntry> {
    let title = json_str(v, &["title", "name"]);
    if title.is_empty() {
        return None;
    }
    let tmdb_id = extract_id_i32(v, &["tmdb", "tmdbid"], &["tmdbid", "tmdb_id", "id"]);
    if tmdb_id <= 0 {
        return None;
    }
    let type_str = json_str(v, &["mediatype", "type"]).to_ascii_lowercase();
    let is_tv = if type_str == "show" || type_str == "tv" || type_str == "series" {
        true
    } else if type_str == "movie" {
        false
    } else {
        default_is_tv
    };
    let mut score = json_i32(v, &["score"]);
    let score_average = json_f64(v, &["score_average"]);
    let year = json_i32(v, &["release_year", "year"]);
    let release_date = json_str(v, &["released", "release_date", "first_aired"]);
    let year = if year > 0 {
        year
    } else {
        release_date
            .get(..4)
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0)
    };
    let ratings = parse_ratings(v, score, is_tv);
    if score == 0 {
        if let Some(mdb) = ratings.iter().find(|r| r.source == "mdblist") {
            score = mdb.score_100;
        }
    }

    Some(MdbListBrowseEntry {
        tmdb_id,
        imdb_id: extract_id_str(v, &["imdb", "imdbid"], &["imdb_id", "imdbid"]),
        trakt_id: extract_id_i32(v, &["trakt", "traktid"], &["traktid", "trakt_id"]),
        title,
        is_tv,
        year,
        release_date,
        released_digital: json_str(v, &["released_digital"]),
        poster_path: normalize_tmdb_image_path(json_str(v, &["poster", "poster_path"])),
        backdrop_path: normalize_tmdb_image_path(json_str(v, &["backdrop", "backdrop_path"])),
        overview: json_str(v, &["description", "overview"]),
        genres: extract_string_list(v, "genres", &["title", "name"]),
        runtime: json_i32(v, &["runtime"]),
        certification: json_str(v, &["certification"]),
        score,
        score_average,
        ratings,
    })
}

fn merge_browse_entry(dst: &mut MdbListBrowseEntry, src: &MdbListBrowseEntry) {
    if dst.poster_path.is_empty() {
        dst.poster_path = src.poster_path.clone();
    }
    if dst.backdrop_path.is_empty() {
        dst.backdrop_path = src.backdrop_path.clone();
    }
    if dst.overview.is_empty() {
        dst.overview = src.overview.clone();
    }
    if dst.genres.is_empty() {
        dst.genres = src.genres.clone();
    }
    if dst.imdb_id.is_empty() {
        dst.imdb_id = src.imdb_id.clone();
    }
    if dst.release_date.is_empty() {
        dst.release_date = src.release_date.clone();
    }
    if dst.released_digital.is_empty() {
        dst.released_digital = src.released_digital.clone();
    }
    if dst.certification.is_empty() {
        dst.certification = src.certification.clone();
    }
    if dst.runtime == 0 {
        dst.runtime = src.runtime;
    }
    if dst.score == 0 {
        dst.score = src.score;
    }
    if dst.score_average == 0.0 {
        dst.score_average = src.score_average;
    }
    if src.ratings.len() > dst.ratings.len() {
        dst.ratings = src.ratings.clone();
    }
}

fn parse_catalog_page(v: &Value, is_tv: bool) -> MdbListBrowsePage {
    let primary_key = if is_tv { "shows" } else { "movies" };
    let arr = v.get(primary_key).and_then(Value::as_array);
    let entries: Vec<MdbListBrowseEntry> = arr
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_browse_item(item, is_tv))
                .collect()
        })
        .unwrap_or_default();

    let pagination = v.get("pagination");
    let next_cursor = pagination
        .and_then(|p| p.get("next_cursor").and_then(Value::as_str))
        .or_else(|| v.get("next_cursor").and_then(Value::as_str))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let has_more = pagination
        .and_then(|p| p.get("has_more").and_then(Value::as_bool))
        .unwrap_or(next_cursor.is_some());

    let total_results = pagination
        .map(|p| json_i32(p, &["total", "total_items", "total_results"]))
        .filter(|&n| n > 0)
        .unwrap_or(entries.len() as i32);

    MdbListBrowsePage {
        entries,
        official_list: false,
        next_cursor,
        has_more,
        total_results,
    }
}

fn parse_search_page(v: &Value, is_tv: bool) -> MdbListBrowsePage {
    let entries: Vec<MdbListBrowseEntry> = v
        .get("search")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_browse_item(item, is_tv))
                .collect()
        })
        .unwrap_or_default();
    let total_results = json_i32(v, &["total"]).max(entries.len() as i32);
    MdbListBrowsePage {
        entries,
        official_list: false,
        next_cursor: None,
        has_more: false,
        total_results,
    }
}

fn format_episode_summary(ep: &Value) -> String {
    if ep.is_null() {
        return String::new();
    }
    let code = json_str(ep, &["display_code"]);
    let season = json_i32(ep, &["season"]);
    let number = json_i32(ep, &["episode"]);
    let code = if !code.is_empty() {
        code
    } else if season > 0 && number > 0 {
        format!("S{season:02}E{number:02}")
    } else {
        String::new()
    };
    let title = json_str(ep, &["title", "name"]);
    let air = json_str(ep, &["air_date"]);
    let air_short = air.get(..10).unwrap_or(&air);

    let mut parts = Vec::new();
    if !code.is_empty() {
        parts.push(code);
    }
    if !title.is_empty() {
        parts.push(title);
    }
    let mut out = parts.join(" · ");
    if !air_short.is_empty() {
        if out.is_empty() {
            out = air_short.to_string();
        } else {
            out.push_str(&format!(" ({air_short})"));
        }
    }
    out
}

fn parse_media_detail(v: &Value, fallback_tmdb_id: i32, default_is_tv: bool) -> MdbListMediaDetail {
    let base = parse_browse_item(v, default_is_tv).unwrap_or_default();
    let tmdb_id = if base.tmdb_id > 0 {
        base.tmdb_id
    } else {
        fallback_tmdb_id
    };

    // Combine `streams` and `watch_providers` deduplicated
    let mut streams = extract_string_list(v, "streams", &["name", "title"]);
    let mut seen_streams: HashSet<String> =
        streams.iter().map(|s| s.to_ascii_lowercase()).collect();
    for wp in extract_string_list(v, "watch_providers", &["name", "title"]) {
        if seen_streams.insert(wp.to_ascii_lowercase()) {
            streams.push(wp);
        }
    }

    let keywords: Vec<String> = v
        .get("keywords")
        .and_then(Value::as_array)
        .map(|arr| {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for item in arr {
                let raw = if let Some(s) = item.as_str() {
                    s.trim().to_string()
                } else {
                    json_str(item, &["name", "title"])
                };
                if raw.is_empty() || is_internal_keyword(&raw) {
                    continue;
                }
                if seen.insert(raw.to_ascii_lowercase()) {
                    out.push(title_case_if_lower(&raw));
                }
            }
            out
        })
        .unwrap_or_default();

    let seasons_count = v
        .get("seasons")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|s| json_i32(s, &["season_number"]) > 0)
                .count() as i32
        })
        .filter(|&n| n > 0)
        .unwrap_or_else(|| json_i32(v, &["number_of_seasons", "seasons_count"]));

    let episodes_count = json_i32(v, &["number_of_episodes", "aired_episodes", "episodes"]);
    let network = json_str(v, &["network"]);
    let studio = {
        let s = json_str(v, &["studio"]);
        if !s.is_empty() {
            s
        } else {
            let pcs = extract_string_list(v, "production_companies", &["name", "title"]);
            if !pcs.is_empty() {
                pcs.into_iter().take(2).collect::<Vec<_>>().join(", ")
            } else {
                extract_string_list(v, "studios", &["name", "title"])
                    .into_iter()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
    };

    let age_rating = {
        let age = json_i32(v, &["age_rating", "commonsense"]);
        let age = if age > 0 {
            age
        } else {
            v.get("commonsense_media")
                .map(|c| json_i32(c, &["common_sense"]))
                .unwrap_or(0)
        };
        if age > 0 {
            format!("{age}+")
        } else {
            json_str(v, &["age_rating"])
        }
    };

    // For TV shows, MDBList's top-level `runtime` is often total series runtime (e.g. 1637m).
    // Prefer an episode's runtime when available, or ignore absurdly large per-episode numbers.
    let runtime = if base.is_tv {
        let ep_rt = v
            .get("last_episode")
            .map(|e| json_i32(e, &["runtime"]))
            .filter(|&m| m > 0)
            .or_else(|| {
                v.get("next_episode")
                    .map(|e| json_i32(e, &["runtime"]))
                    .filter(|&m| m > 0)
            });
        ep_rt.unwrap_or(if base.runtime <= 180 { base.runtime } else { 0 })
    } else {
        base.runtime
    };

    let language = {
        let lang = json_str(v, &["spoken_language", "language"]);
        if lang.len() == 2 {
            match lang.to_ascii_lowercase().as_str() {
                "en" => "English".to_string(),
                "ja" => "Japanese".to_string(),
                "ko" => "Korean".to_string(),
                "fr" => "French".to_string(),
                "es" => "Spanish".to_string(),
                "de" => "German".to_string(),
                "it" => "Italian".to_string(),
                "zh" => "Chinese".to_string(),
                "pt" => "Portuguese".to_string(),
                "tr" => "Turkish".to_string(),
                "hi" => "Hindi".to_string(),
                _ => lang.to_ascii_uppercase(),
            }
        } else {
            lang
        }
    };
    let country = json_str(v, &["country"]).to_ascii_uppercase();
    let status = title_case_if_lower(&json_str(v, &["status"]));
    let awards = json_str(v, &["awards"]);
    let budget = format_money(json_u64(v, &["budget"]));
    let revenue = format_money(json_u64(v, &["revenue"]));

    MdbListMediaDetail {
        tmdb_id,
        imdb_id: base.imdb_id,
        trakt_id: base.trakt_id,
        tvdb_id: extract_id_i32(v, &["tvdb", "tvdbid"], &["tvdbid", "tvdb_id"]),
        mal_id: extract_id_i32(v, &["mal", "malid"], &["malid", "mal_id"]),
        title: base.title,
        tagline: json_str(v, &["tagline"]),
        is_tv: base.is_tv,
        year: base.year,
        release_date: base.release_date,
        released_digital: base.released_digital,
        runtime,
        status,
        certification: base.certification,
        age_rating,
        language,
        country,
        overview: base.overview,
        poster_path: base.poster_path,
        backdrop_path: base.backdrop_path,
        trailer_url: json_str(v, &["trailer"]),
        awards,
        budget,
        revenue,
        genres: base.genres,
        streams,
        keywords,
        seasons_count,
        episodes_count,
        network,
        studio,
        last_episode: v
            .get("last_episode")
            .map(format_episode_summary)
            .unwrap_or_default(),
        next_episode: v
            .get("next_episode")
            .map(format_episode_summary)
            .unwrap_or_default(),
        score: base.score,
        score_average: base.score_average,
        ratings: base.ratings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config() -> (tempfile::TempDir, Arc<ConfigStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ConfigStore::for_test(dir.path().join("config.json")));
        (dir, store)
    }

    #[test]
    fn ranked_browse_preserves_filters_across_catalog_and_list_pages() {
        let query = DiscoverBrowseQuery {
            sort: "mdb-score".into(),
            genre_id: 28,
            decade: 2020,
            ..Default::default()
        };
        let (path, params) = browse_request(&query, None, false);
        let params: HashMap<_, _> = params.into_iter().collect();
        assert_eq!(path, "/catalog/movie");
        assert_eq!(params["sort"], "score");
        assert_eq!(params["sort_order"], "desc");
        assert_eq!(params["year_min"], "2020");
        assert_eq!(params["year_max"], "2029");
        assert_eq!(params["genre"], "action");

        let (path, params) = browse_request(&query, Some("page2"), true);
        let params: HashMap<_, _> = params.into_iter().collect();
        assert_eq!(path, "/lists/official/popular/items");
        assert_eq!(params["mediatype"], "movie");
        assert_eq!(params["cursor"], "page2");
        assert_eq!(params["sort"], "score");
        assert_eq!(params["order"], "asc");
        assert_eq!(params["released_from"], "2020-01-01");
        assert_eq!(params["released_to"], "2029-12-31");
        assert_eq!(params["filter_genre"], "action");
    }

    #[test]
    fn catalog_preserves_the_requested_media_type_and_cursor() {
        let response = serde_json::json!({
            "movies": [],
            "shows": [{"title":"Show", "ids":{"tmdb":33}}],
            "pagination":{"has_more":true,"next_cursor":"page2"}
        });
        assert!(parse_catalog_page(&response, false).entries.is_empty());
        let page = parse_catalog_page(&response, true);
        assert_eq!(page.entries[0].tmdb_id, 33);
        assert!(page.has_more);
        assert_eq!(page.next_cursor.as_deref(), Some("page2"));
    }

    #[tokio::test]
    #[ignore = "uses configured provider keys and MDBList catalog quota"]
    async fn live_discover_provider_rankings_and_search() -> Result<()> {
        use crate::metadata::tmdb::TMDBAPI;
        use crate::storage::tmdb_store::TMDBStore;
        let cfg = Arc::new(ConfigStore::load()?);
        let mdb = MDBListAPI::new(cfg.clone());
        let tmdb = TMDBAPI::new(cfg, Arc::new(TMDBStore::load()?));
        let mut query = DiscoverBrowseQuery {
            sort: "mdb-score".into(),
            ..Default::default()
        };
        let first = match mdb.discover_browse(&query, None, false).await {
            Err(e) if MDBListAPI::is_catalog_limit(&e) => {
                mdb.discover_browse(&query, None, true).await?
            }
            other => other?,
        };
        assert!(!first.entries.is_empty());
        println!(
            "MDBList (official={}): {:?}",
            first.official_list,
            first
                .entries
                .iter()
                .take(3)
                .map(|e| (&e.title, e.score))
                .collect::<Vec<_>>()
        );
        assert!(first.entries[0].score > 0);
        if let Some(cursor) = first.next_cursor.as_deref() {
            let second = mdb
                .discover_browse(&query, Some(cursor), first.official_list)
                .await?;
            assert!(!second.entries.is_empty());
            assert_ne!(first.entries[0].tmdb_id, second.entries[0].tmdb_id);
        }
        query.sort = "rate-high".into();
        let ranked = tmdb.discover_browse(&query).await?;
        assert!(!ranked.results.is_empty());
        println!(
            "TMDB: {:?}",
            ranked
                .results
                .iter()
                .take(3)
                .map(|e| e.display_title())
                .collect::<Vec<_>>()
        );
        query.search = "Dune".into();
        let m = mdb.discover_browse(&query, None, false).await?;
        let t = tmdb.discover_browse(&query).await?;
        assert!(m.entries.iter().any(|e| e.title.contains("Dune")));
        assert!(t.results.iter().any(|e| e.display_title().contains("Dune")));
        Ok(())
    }

    #[test]
    fn letterboxd_is_shown_out_of_five() {
        for (value, score) in [
            (9.2, Some(92.0)),
            (4.6, Some(92.0)),
            (9.2, None),
            (4.6, None),
        ] {
            let r =
                build_rating_entry("letterboxd", Some(value), score, 0, "", None, false).unwrap();
            assert_eq!(
                (r.value.as_str(), r.score_100),
                ("4.6", 92),
                "{value} {score:?}"
            );
        }
    }

    #[test]
    fn resolves_local_and_putio_keys_with_fallback() {
        let (_dir, cfg) = temp_config();
        let api = MDBListAPI::new(cfg.clone());

        assert!(api.effective_api_key().is_err());
        assert_eq!(api.active_key_source_label(), None);

        cfg.set_mdblist_putio_key("shared-123").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "shared-123");
        assert_eq!(api.active_key_source_label(), Some("Put.io shared key"));

        // Until a source is chosen, the shared key wins over a local one.
        cfg.set_mdblist_local_key("local-456").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "shared-123");
        assert_eq!(api.active_key_source_label(), Some("Put.io shared key"));

        cfg.set_mdblist_source("local").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "local-456");
        assert_eq!(api.active_key_source_label(), Some("Local key"));

        cfg.set_mdblist_source("putio").unwrap();
        cfg.set_mdblist_putio_key("").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "local-456");
        assert_eq!(api.active_key_source_label(), Some("Local key"));
    }

    #[test]
    fn formats_user_quota_in_success_message() {
        let parsed: MdbListUserResponse = serde_json::from_str(
            r#"{"user_id":1,"username":"demo","api_requests":1000,"api_requests_count":42}"#,
        )
        .unwrap();
        assert_eq!(
            format_test_success("Put.io shared key", &parsed),
            "Put.io shared key is valid and working (42/1000 daily requests used)."
        );
    }

    #[test]
    fn prefers_nested_tmdb_id_over_internal_mdblist_id_and_parses_search_shape() {
        let batch_item: Value = serde_json::from_str(
            r#"{
                "id": 948505,
                "title": "Dune: Part Two",
                "year": 2024,
                "score": 86,
                "ids": {"imdb": "tt15239678", "trakt": 537449, "tmdb": 693134},
                "poster": "https://image.tmdb.org/t/p/original/6izwz7rsy95ARzTR3poZ8H6c5pp.jpg"
            }"#,
        )
        .unwrap();
        let parsed = parse_browse_item(&batch_item, false).unwrap();
        assert_eq!(parsed.tmdb_id, 693134);
        assert_eq!(parsed.imdb_id, "tt15239678");
        assert_eq!(parsed.poster_path, "/6izwz7rsy95ARzTR3poZ8H6c5pp.jpg");

        let search_resp: Value = serde_json::from_str(
            r#"{
                "search": [
                    {
                        "title": "Dune: Part Two",
                        "year": 2024,
                        "score": 86,
                        "type": "movie",
                        "ids": {"imdbid": "tt15239678", "tmdbid": 693134, "traktid": 537449}
                    }
                ],
                "total": 1
            }"#,
        )
        .unwrap();
        let sp = parse_search_page(&search_resp, false);
        assert_eq!(sp.entries.len(), 1);
        assert_eq!(sp.entries[0].tmdb_id, 693134);
        assert_eq!(sp.entries[0].imdb_id, "tt15239678");
    }

    #[test]
    fn parses_full_media_detail_with_all_ratings_streams_awards_and_tv_episode_runtime() {
        let raw: Value = serde_json::from_str(
            r#"{
                "id": 948505,
                "title": "Dune: Part Two",
                "year": 2024,
                "released": "2024-02-27",
                "released_digital": "2024-04-15",
                "description": "Follow the mythic journey.",
                "runtime": 167,
                "budget": 190000000,
                "revenue": 714844358,
                "score": 86,
                "score_average": 86,
                "ids": {"imdb": "tt15239678", "trakt": 537449, "tmdb": 693134},
                "type": "movie",
                "certification": "M",
                "commonsense": true,
                "age_rating": 13,
                "status": "Released",
                "spoken_language": "en",
                "country": "US",
                "awards": "Won: 2 Oscars.",
                "trailer": "https://www.youtube.com/watch?v=U2Qp5pL3ovA",
                "backdrop": "https://image.tmdb.org/t/p/w1920_and_h800_multi_faces/eZ23.jpg",
                "production_companies": [{"id": 923, "name": "Legendary Entertainment"}],
                "ratings": [
                    {"source": "imdb", "value": 8.4, "score": 84, "votes": 812275, "url": 54},
                    {"source": "tomatoes", "value": 92, "score": 92, "votes": 456, "url": "/m/dune_part_two", "fresh": 1},
                    {"source": "popcorn", "value": 95, "score": 95, "votes": 5000, "url": "/m/dune_part_two"},
                    {"source": "metacritic", "value": 79, "score": 79, "votes": 62, "url": "/dune-part-two"},
                    {"source": "letterboxd", "value": 4.4, "score": 88, "votes": 3870320, "url": "/film/dune-part-two/"},
                    {"source": "rogerebert", "value": 3.5, "score": null, "votes": null, "url": "dune-part-two-movie-review-2024"}
                ],
                "streams": [],
                "watch_providers": [{"id": 1899, "name": "HBO Max"}],
                "keywords": [
                    {"id": 1, "name": "4k-blu-ray"},
                    {"id": 2, "name": "desert"}
                ]
            }"#,
        )
        .unwrap();

        let detail = parse_media_detail(&raw, 693134, false);
        assert_eq!(detail.tmdb_id, 693134);
        assert_eq!(detail.studio, "Legendary Entertainment");
        assert_eq!(detail.budget, "$190M");
        assert_eq!(detail.revenue, "$715M");
        assert_eq!(detail.awards, "Won: 2 Oscars.");
        assert_eq!(detail.age_rating, "13+");
        assert_eq!(detail.language, "English");
        assert_eq!(detail.streams, vec!["HBO Max"]);
        assert_eq!(detail.keywords, vec!["Desert"]);
        assert_eq!(detail.backdrop_path, "/eZ23.jpg");

        let ebert = detail
            .ratings
            .iter()
            .find(|r| r.source == "rogerebert")
            .unwrap();
        assert_eq!(
            ebert.url,
            "https://www.rogerebert.com/reviews/dune-part-two-movie-review-2024"
        );
        let mc = detail
            .ratings
            .iter()
            .find(|r| r.source == "metacritic")
            .unwrap();
        assert_eq!(mc.url, "https://www.metacritic.com/movie/dune-part-two");
    }

    /// Live smoke test against MDBList using the user's configured PutMPV config.
    /// Run manually with: `LIBRARY_PATH=/opt/homebrew/lib cargo test --bin putmpv live_mdblist -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_mdblist_endpoints_work_with_configured_key() {
        let cfg = Arc::new(ConfigStore::load().expect("load config"));
        let api = MDBListAPI::new(cfg);
        assert!(
            api.active_key_source_label().is_some(),
            "no MDBList key configured"
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let ok_msg = api.test_api_key().await.expect("test_api_key");
            println!("test_api_key: {ok_msg}");

            let search = api.search_media("Dune", false, 0).await.expect("search");
            assert!(!search.entries.is_empty(), "search returned no results");
            let first = &search.entries[0];
            println!(
                "search[0]: {} ({}) tmdb={} ratings={} poster={}",
                first.title,
                first.year,
                first.tmdb_id,
                first.ratings.len(),
                first.poster_path
            );
            assert!(first.tmdb_id > 0);
            assert!(!first.ratings.is_empty());

            let detail = api
                .get_media_detail(693134, false)
                .await
                .expect("movie detail");
            println!(
                "detail movie: {} score={} ratings={} streams={} awards={}",
                detail.title,
                detail.score,
                detail.ratings.len(),
                detail.streams.len(),
                detail.awards
            );
            assert!(detail.ratings.len() >= 5);
            assert!(!detail.streams.is_empty());

            let show_detail = api
                .get_media_detail(94997, true)
                .await
                .expect("show detail");
            println!(
                "detail show: {} runtime={}m/ep ratings={} last_ep={}",
                show_detail.title,
                show_detail.runtime,
                show_detail.ratings.len(),
                show_detail.last_episode
            );
            assert!(show_detail.runtime > 0 && show_detail.runtime <= 180);
            assert!(show_detail.ratings.len() >= 4);
        });
    }
}
