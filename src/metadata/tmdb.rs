#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use super::api::PendingRequests;
use anyhow::{anyhow, Result};
use regex::Regex;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::config::ConfigStore;
use crate::storage::tmdb_store::{TMDBCache, TMDBStore};

const BASE_URL: &str = "https://api.themoviedb.org/3";
const LANGUAGE: &str = "en-US";
const IMAGE_LANGUAGES: &str = "en,null";

#[derive(Debug, Clone)]
#[allow(clippy::upper_case_acronyms)]
pub struct TMDBAPI {
    pending: Arc<PendingRequests<Value>>,
    http: Client,
    cfg: Arc<ConfigStore>,
    cache: Arc<TMDBStore>,
}

impl TMDBAPI {
    pub fn new(cfg: Arc<ConfigStore>, cache: Arc<TMDBStore>) -> Self {
        let http = Client::builder()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .user_agent("PutMPV/1.0")
            .build()
            .expect("reqwest client build");
        Self {
            pending: Arc::default(),
            http,
            cfg,
            cache,
        }
    }

    pub fn effective_api_key(&self) -> Result<String> {
        let local = self.cfg.tmdb_local_key();
        let putio = self.cfg.tmdb_putio_key();
        let has_local = !local.is_empty();
        let has_putio = !putio.is_empty();
        match (has_local, has_putio, self.cfg.tmdb_source().as_str()) {
            (false, false, _) => Err(anyhow!("no TMDB API key configured")),
            (true, false, _) => Ok(local),
            (false, true, _) => Ok(putio),
            (true, true, "putio") => Ok(putio),
            (true, true, _) => Ok(local),
        }
    }

    pub fn active_key_source_label(&self) -> Option<&'static str> {
        let local = self.cfg.tmdb_local_key();
        let putio = self.cfg.tmdb_putio_key();
        let has_local = !local.is_empty();
        let has_putio = !putio.is_empty();
        match (has_local, has_putio, self.cfg.tmdb_source().as_str()) {
            (false, false, _) => None,
            (true, false, _) => Some("Local key"),
            (false, true, _) => Some("Put.io shared key"),
            (true, true, "putio") => Some("Put.io shared key"),
            (true, true, _) => Some("Local key"),
        }
    }

    pub async fn test_api_key(&self) -> Result<&'static str> {
        let source = self
            .active_key_source_label()
            .ok_or_else(|| anyhow!("No TMDB API key configured"))?;
        self.request_json("/configuration", &[]).await?;
        Ok(source)
    }

    pub async fn discover_browse(&self, query: &DiscoverBrowseQuery) -> Result<DiscoverBrowsePage> {
        let page = query.page.max(1);
        let search = query.search.trim();
        let (path, params) = if !search.is_empty() {
            let mut params = vec![
                ("language", LANGUAGE.to_string()),
                ("include_adult", "false".to_string()),
                ("query", search.to_string()),
                ("page", page.to_string()),
            ];
            if query.year > 0 {
                params.push((
                    if query.is_tv {
                        "first_air_date_year"
                    } else {
                        "primary_release_year"
                    },
                    query.year.to_string(),
                ));
            }
            (
                if query.is_tv {
                    "/search/tv"
                } else {
                    "/search/movie"
                },
                params,
            )
        } else if query.sort == "pop-week" && query.decade == 0 && query.genre_id == 0 {
            let params = vec![
                ("language", LANGUAGE.to_string()),
                ("page", page.to_string()),
            ];
            (
                if query.is_tv {
                    "/trending/tv/week"
                } else {
                    "/trending/movie/week"
                },
                params,
            )
        } else {
            let today_days = unix_days_now();
            let params = build_discover_browse_params(query, today_days);
            (
                if query.is_tv {
                    "/discover/tv"
                } else {
                    "/discover/movie"
                },
                params,
            )
        };

        let val = self.request_json(path, &params).await?;
        let mut parsed: DiscoverChartResponse = serde_json::from_value(val)?;
        let default_type = if query.is_tv { "tv" } else { "movie" };
        for entry in &mut parsed.results {
            if entry.media_type.is_empty() {
                entry.media_type = default_type.into();
            }
        }
        parsed.results.retain(|e| {
            e.id != 0 && e.media_type != "person" && !e.display_title().trim().is_empty()
        });

        Ok(DiscoverBrowsePage {
            page: parsed.page.max(page),
            total_pages: parsed.total_pages.max(1),
            total_results: parsed.total_results.max(parsed.results.len() as i32),
            results: parsed.results,
        })
    }

    pub async fn discover_charts(&self) -> Result<DiscoverCharts> {
        let lang = [("language", LANGUAGE.to_string())];
        let streaming_params = [
            ("language", LANGUAGE.to_string()),
            ("sort_by", "popularity.desc".to_string()),
            ("with_release_type", "4".to_string()),
            ("vote_count.gte", "50".to_string()),
        ];

        let (airing, theaters, streaming, trending, upcoming) = tokio::join!(
            self.request_json("/tv/on_the_air", &lang),
            self.request_json("/movie/now_playing", &lang),
            self.request_json("/discover/movie", &streaming_params),
            self.request_json("/trending/all/week", &lang),
            self.request_json("/movie/upcoming", &lang),
        );

        let mut first_err: Option<anyhow::Error> = None;
        let mut take_results = |res: Result<Value>,
                                default_tv: Option<bool>|
         -> Vec<DiscoverChartEntry> {
            match res {
                Ok(val) => serde_json::from_value::<DiscoverChartResponse>(val)
                    .map(|r| {
                        r.results
                            .into_iter()
                            .filter_map(|mut e| {
                                if e.media_type == "person" {
                                    return None;
                                }
                                if e.media_type.is_empty() {
                                    if let Some(is_tv) = default_tv {
                                        e.media_type = if is_tv { "tv" } else { "movie" }.into();
                                    }
                                }
                                Some(e)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    Vec::new()
                }
            }
        };

        let airing_tv = take_results(airing, Some(true));
        let in_theaters = take_results(theaters, Some(false));
        let streaming_movies = take_results(streaming, Some(false));
        let trending_week = take_results(trending, None);
        let coming_soon = take_results(upcoming, Some(false));

        if airing_tv.is_empty()
            && in_theaters.is_empty()
            && streaming_movies.is_empty()
            && trending_week.is_empty()
            && coming_soon.is_empty()
        {
            if let Some(err) = first_err {
                return Err(err);
            }
        }

        Ok(DiscoverCharts {
            airing_tv,
            streaming_movies,
            in_theaters,
            trending_week,
            coming_soon,
        })
    }

    pub fn series_snapshot(&self, id: i32) -> TMDBCache {
        self.cache.series_snapshot(id)
    }

    pub fn get_cache_snapshot(&self) -> Result<TMDBCache> {
        self.cache.get_cache_snapshot()
    }

    pub async fn search_movie(&self, query: &str, page: i32) -> Result<Vec<MovieSearchResult>> {
        let (clean_query, year) = clean_query_with_year(query);
        let mut params = vec![
            ("query", clean_query),
            ("include_adult", "false".to_string()),
            ("language", LANGUAGE.to_string()),
        ];
        if page > 0 {
            params.push(("page", page.to_string()));
        }
        if let Some(year) = year {
            params.push(("year", year));
        }
        let key = format!("search/movie:{params:?}");
        let data = self
            .pending
            .run(&key, self.request_json("/search/movie", &params))
            .await?;
        let response: MovieSearchResponse = serde_json::from_value(data)?;
        Ok(response.results)
    }

    pub async fn search_tv(&self, query: &str, page: i32) -> Result<Vec<TVSearchResult>> {
        let (clean_query, year) = clean_query_with_year(query);
        let mut params = vec![
            ("query", clean_query),
            ("include_adult", "false".to_string()),
            ("language", LANGUAGE.to_string()),
        ];
        if page > 0 {
            params.push(("page", page.to_string()));
        }
        if let Some(year) = year {
            params.push(("year", year));
        }
        let key = format!("search/tv:{params:?}");
        let data = self
            .pending
            .run(&key, self.request_json("/search/tv", &params))
            .await?;
        let response: TVSearchResponse = serde_json::from_value(data)?;
        Ok(response.results)
    }

    pub async fn get_movie_details(&self, movie_id: i32) -> Result<MovieDetails> {
        let key = format!("movie_{movie_id}_details_{LANGUAGE}");
        self.cached_request(
            &key,
            &format!("/movie/{movie_id}"),
            &[("language", LANGUAGE.to_string())],
        )
        .await
    }

    pub async fn get_movie_credits(&self, movie_id: i32) -> Result<MovieCredits> {
        self.cached_request(
            &format!("movie_{movie_id}_credits_{LANGUAGE}"),
            &format!("/movie/{movie_id}/credits"),
            &[("language", LANGUAGE.to_string())],
        )
        .await
    }

    pub async fn get_tv_series_details(&self, series_id: i32) -> Result<TVSeriesDetails> {
        let key = format!("tv_{series_id}_details_{LANGUAGE}");
        self.cached_request(
            &key,
            &format!("/tv/{series_id}"),
            &[("language", LANGUAGE.to_string())],
        )
        .await
    }

    /// ID enrichment for an already scraped show, without searching or matching files.
    pub async fn get_tv_external_ids(
        &self,
        series_id: i32,
    ) -> Result<crate::segments::ExternalIds> {
        self.cached_request(
            &format!("tv_{series_id}_external_ids"),
            &format!("/tv/{series_id}/external_ids"),
            &[],
        )
        .await
    }

    /// Episode IMDb IDs never change, so they stay cached like other TMDB data.
    pub async fn get_tv_episode_external_ids(
        &self,
        series_id: i32,
        season_number: i32,
        episode_number: i32,
    ) -> Result<crate::segments::ExternalIds> {
        self.cached_request(
            &episode_external_ids_key(series_id, season_number, episode_number),
            &format!(
                "/tv/{series_id}/season/{season_number}/episode/{episode_number}/external_ids"
            ),
            &[],
        )
        .await
    }

    pub async fn get_tv_season_details(
        &self,
        series_id: i32,
        season_number: i32,
    ) -> Result<TVSeasonDetails> {
        let key = format!("tv_{series_id}_season_{season_number}_{LANGUAGE}");
        let mut season: TVSeasonDetails = self
            .cached_request(
                &key,
                &format!("/tv/{series_id}/season/{season_number}"),
                &[("language", LANGUAGE.to_string())],
            )
            .await?;
        if season.episode_count == 0 && !season.episodes.is_empty() {
            season.episode_count = season.episodes.len() as i32;
        }
        Ok(season)
    }

    pub async fn get_movie_images(&self, movie_id: i32) -> Result<MovieImages> {
        let key = format!("movie_{movie_id}_images_{LANGUAGE}_{IMAGE_LANGUAGES}");
        self.cached_request(
            &key,
            &format!("/movie/{movie_id}/images"),
            &[
                ("language", LANGUAGE.to_string()),
                ("include_image_language", IMAGE_LANGUAGES.to_string()),
            ],
        )
        .await
    }

    pub async fn get_tv_episode_images(
        &self,
        series_id: i32,
        season_number: i32,
        episode_number: i32,
    ) -> Result<TVEpisodeImages> {
        let key = format!(
            "tv_{series_id}_episode_images_{season_number}_{episode_number}_{LANGUAGE}_{IMAGE_LANGUAGES}"
        );
        self.cached_request(
            &key,
            &format!("/tv/{series_id}/season/{season_number}/episode/{episode_number}/images"),
            &[
                ("language", LANGUAGE.to_string()),
                ("include_image_language", IMAGE_LANGUAGES.to_string()),
            ],
        )
        .await
    }

    async fn cached_request<T: serde::de::DeserializeOwned>(
        &self,
        cache_key: &str,
        endpoint: &str,
        params: &[(&str, String)],
    ) -> Result<T> {
        if let Some(data) = self.cache.get_cached_data(cache_key) {
            if let Ok(parsed) = serde_json::from_value::<T>(data) {
                return Ok(parsed);
            }
        }
        let data = self
            .pending
            .run(cache_key, async {
                if let Some(data) = self.cache.get_cached_data(cache_key) {
                    if serde_json::from_value::<T>(data.clone()).is_ok() {
                        return Ok(data);
                    }
                }
                let data = self.request_json(endpoint, params).await?;
                self.cache.set_cached_data(cache_key, data.clone())?;
                Ok(data)
            })
            .await?;
        Ok(serde_json::from_value(data)?)
    }

    async fn request_json(&self, endpoint: &str, params: &[(&str, String)]) -> Result<Value> {
        let key = self.effective_api_key()?.trim().to_string();
        let url = format!("{BASE_URL}{endpoint}");
        let mut query = Vec::with_capacity(params.len() + 1);
        let is_bearer = key.starts_with("eyJ") && key.len() > 60;
        if !is_bearer {
            query.push(("api_key", key.clone()));
        }
        for (name, value) in params {
            query.push((*name, value.clone()));
        }
        let mut req = self.http.get(url).query(&query);
        if is_bearer {
            req = req.bearer_auth(&key);
        }
        // A v3 API key is part of the request URL; keep it out of error messages.
        let resp = req.send().await.map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        let body = resp.bytes().await.map_err(reqwest::Error::without_url)?;
        if status != StatusCode::OK {
            return Err(anyhow!(
                "TMDB API request failed with status {status}: {}",
                String::from_utf8_lossy(&body)
            ));
        }
        Ok(serde_json::from_slice(&body)?)
    }
}

fn episode_external_ids_key(series_id: i32, season_number: i32, episode_number: i32) -> String {
    format!(
        "tv_{series_id}_{}",
        episode_external_ids_subkey(season_number, episode_number)
    )
}

/// Key of an episode's external IDs within its show's cache entries.
pub fn episode_external_ids_subkey(season_number: i32, episode_number: i32) -> String {
    format!("episode_external_ids_{season_number}_{episode_number}")
}

fn clean_query_with_year(query: &str) -> (String, Option<String>) {
    // Only a separate trailing year is a filter. Preserve titles such as
    // "1917", "2001 A Space Odyssey".
    let query = query.trim();
    static YEAR_RE: once_cell::sync::Lazy<Regex> =
        once_cell::sync::Lazy::new(|| Regex::new(r"\s+\(?((?:19|20)\d{2})\)?$").unwrap());
    if let Some(caps) = YEAR_RE.captures(query) {
        let prefix = query[..caps.get(0).unwrap().start()].trim();
        return (prefix.to_string(), Some(caps[1].to_string()));
    }
    (query.to_string(), None)
}

fn null_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverBrowseQuery {
    /// `false` = Movies, `true` = TV shows.
    pub is_tv: bool,
    /// `0` = Any decade, `-1` = Upcoming, `1870..=2020` = Decade start year.
    pub decade: i32,
    /// `0` = All years in decade, or explicit year e.g. `2024`.
    pub year: i32,
    /// `0` = Any genre, or TMDB genre id.
    pub genre_id: i32,
    /// Sort identifier matching Discover UI (`pop-month`, `pop-week`, `pop-year`,
    /// `pop-all`, `date-new`, `date-old`, `rate-high`, `rate-low`, `len-short`,
    /// `len-long`, `name`).
    pub sort: String,
    /// Optional search query; when non-empty queries `/search/movie` or `/search/tv`.
    pub search: String,
    /// 1-based page number.
    pub page: i32,
}

impl Default for DiscoverBrowseQuery {
    fn default() -> Self {
        Self {
            is_tv: false,
            decade: 2020,
            year: 0,
            genre_id: 0,
            sort: "pop-month".to_string(),
            search: String::new(),
            page: 1,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiscoverBrowsePage {
    pub page: i32,
    pub total_pages: i32,
    pub total_results: i32,
    pub results: Vec<DiscoverChartEntry>,
}

fn unix_days_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(20_000)
}

fn format_ymd_from_unix_days(days: i64) -> String {
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

fn map_movie_genre_to_tv(genre_id: i32) -> i32 {
    match genre_id {
        28 | 12 => 10759,  // Action / Adventure -> Action & Adventure
        878 | 14 => 10765, // Sci-Fi / Fantasy -> Sci-Fi & Fantasy
        10752 => 10768,    // War -> War & Politics
        other => other,
    }
}

fn build_discover_browse_params(
    query: &DiscoverBrowseQuery,
    today_days: i64,
) -> Vec<(&'static str, String)> {
    let mut params = vec![
        ("language", LANGUAGE.to_string()),
        ("include_adult", "false".to_string()),
        ("page", query.page.max(1).to_string()),
    ];

    let upcoming = query.decade < 0;
    let today_str = format_ymd_from_unix_days(today_days);
    let tomorrow_str = format_ymd_from_unix_days(today_days + 1);
    let (date_gte_key, date_lte_key) = if query.is_tv {
        ("first_air_date.gte", "first_air_date.lte")
    } else {
        ("primary_release_date.gte", "primary_release_date.lte")
    };

    let (sort_by, min_votes, runtime_lte, runtime_gte, cap_release_to_today) =
        match query.sort.as_str() {
            "name" => (
                if query.is_tv {
                    "original_name.asc"
                } else {
                    "original_title.asc"
                },
                Some(50),
                None,
                None,
                false,
            ),
            "date-new" => (
                if query.is_tv {
                    "first_air_date.desc"
                } else {
                    "primary_release_date.desc"
                },
                Some(20),
                None,
                None,
                !upcoming,
            ),
            "date-old" => (
                if query.is_tv {
                    "first_air_date.asc"
                } else {
                    "primary_release_date.asc"
                },
                Some(20),
                None,
                None,
                false,
            ),
            "rate-high" => (
                "vote_average.desc",
                Some(if query.is_tv { 150 } else { 300 }),
                None,
                None,
                false,
            ),
            "rate-low" => (
                "vote_average.asc",
                Some(if query.is_tv { 150 } else { 300 }),
                None,
                None,
                false,
            ),
            "len-short" => (
                "popularity.desc",
                Some(50),
                Some(if query.is_tv { 35 } else { 95 }),
                Some(if query.is_tv { 15 } else { 40 }),
                false,
            ),
            "len-long" => (
                "popularity.desc",
                Some(50),
                None,
                Some(if query.is_tv { 50 } else { 135 }),
                false,
            ),
            "pop-all" => ("vote_count.desc", None, None, None, false),
            "pop-week" => ("popularity.desc", Some(50), None, None, false),
            "pop-year" => (
                "popularity.desc",
                Some(if query.is_tv { 250 } else { 500 }),
                None,
                None,
                false,
            ),
            _ => (
                "popularity.desc",
                Some(if query.is_tv { 50 } else { 100 }),
                None,
                None,
                false,
            ),
        };

    params.push(("sort_by", sort_by.to_string()));

    if upcoming {
        params.push((date_gte_key, tomorrow_str));
    } else if query.year > 0 {
        params.push((date_gte_key, format!("{:04}-01-01", query.year)));
        let lte = format!("{:04}-12-31", query.year);
        params.push((
            date_lte_key,
            if cap_release_to_today && lte > today_str {
                today_str
            } else {
                lte
            },
        ));
    } else if query.decade >= 1870 {
        params.push((date_gte_key, format!("{:04}-01-01", query.decade)));
        let lte = format!("{:04}-12-31", query.decade + 9);
        params.push((
            date_lte_key,
            if cap_release_to_today && lte > today_str {
                today_str
            } else {
                lte
            },
        ));
    } else if cap_release_to_today {
        params.push((date_lte_key, today_str));
    }

    if query.genre_id > 0 {
        let gid = if query.is_tv {
            map_movie_genre_to_tv(query.genre_id)
        } else {
            query.genre_id
        };
        params.push(("with_genres", gid.to_string()));
    }
    if !upcoming {
        if let Some(votes) = min_votes {
            params.push(("vote_count.gte", votes.to_string()));
        }
    }
    if let Some(min_rt) = runtime_gte {
        params.push(("with_runtime.gte", min_rt.to_string()));
    }
    if let Some(max_rt) = runtime_lte {
        params.push(("with_runtime.lte", max_rt.to_string()));
    }

    params
}

#[derive(Debug, Clone, Default)]
pub struct DiscoverCharts {
    pub airing_tv: Vec<DiscoverChartEntry>,
    pub streaming_movies: Vec<DiscoverChartEntry>,
    pub in_theaters: Vec<DiscoverChartEntry>,
    pub trending_week: Vec<DiscoverChartEntry>,
    pub coming_soon: Vec<DiscoverChartEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscoverChartResponse {
    #[serde(default)]
    pub page: i32,
    #[serde(default)]
    pub total_pages: i32,
    #[serde(default)]
    pub total_results: i32,
    #[serde(default)]
    pub results: Vec<DiscoverChartEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscoverChartEntry {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub media_type: String,
    #[serde(default, deserialize_with = "null_string")]
    pub title: String,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub backdrop_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub release_date: String,
    #[serde(default, deserialize_with = "null_string")]
    pub first_air_date: String,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub vote_count: i32,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
}

impl DiscoverChartEntry {
    pub fn is_tv(&self) -> bool {
        self.media_type == "tv" || (self.title.is_empty() && !self.name.is_empty())
    }

    pub fn display_title(&self) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else {
            &self.name
        }
    }

    pub fn release_year(&self) -> &str {
        let date = if !self.release_date.is_empty() {
            &self.release_date
        } else {
            &self.first_air_date
        };
        date.get(..4).unwrap_or("")
    }

    pub fn raw_date(&self) -> &str {
        if !self.release_date.is_empty() {
            &self.release_date
        } else {
            &self.first_air_date
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Genre {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovieDetails {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub title: String,
    #[serde(default, deserialize_with = "null_string")]
    pub original_title: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub release_date: String,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub backdrop_path: String,
    #[serde(default)]
    pub runtime: i32,
    #[serde(default)]
    pub genres: Vec<Genre>,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default, deserialize_with = "null_string")]
    pub tagline: String,
    #[serde(default, deserialize_with = "null_string")]
    pub status: String,
    #[serde(default)]
    pub budget: u64,
    #[serde(default)]
    pub revenue: u64,
    #[serde(default)]
    pub vote_count: i32,
    #[serde(default)]
    pub spoken_languages: Vec<SpokenLanguage>,
    #[serde(default)]
    pub production_companies: Vec<MovieNamedEntity>,
    #[serde(default)]
    pub production_countries: Vec<MovieNamedEntity>,
    #[serde(default)]
    pub belongs_to_collection: Option<MovieNamedEntity>,
    #[serde(default, deserialize_with = "null_string")]
    pub imdb_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovieNamedEntity {
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovieCredits {
    #[serde(default)]
    pub cast: Vec<EpisodeGuestStar>,
    #[serde(default)]
    pub crew: Vec<EpisodeCrewCredit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ImageInfo {
    #[serde(default)]
    pub aspect_ratio: f64,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub iso_639_1: Option<String>,
    #[serde(default, deserialize_with = "null_string")]
    pub file_path: String,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub vote_count: i32,
    #[serde(default)]
    pub width: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovieImages {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub backdrops: Vec<ImageInfo>,
    #[serde(default)]
    pub logos: Vec<ImageInfo>,
    #[serde(default)]
    pub posters: Vec<ImageInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Season {
    #[serde(default, deserialize_with = "null_string")]
    pub air_date: String,
    #[serde(default)]
    pub episode_count: i32,
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
    #[serde(default)]
    pub season_number: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CreatedByPerson {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub profile_path: String,
}

/// TMDB TV network (details endpoint).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TvNetwork {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub logo_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SpokenLanguage {
    #[serde(default, deserialize_with = "null_string")]
    pub english_name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub iso_639_1: String,
}

/// `last_episode_to_air` / `next_episode_to_air` subset from TMDB TV details.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TvEpisodeAirRef {
    #[serde(default, deserialize_with = "null_string")]
    pub air_date: String,
    #[serde(default)]
    pub episode_number: i32,
    #[serde(default)]
    pub season_number: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TVSeriesDetails {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub original_name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub tagline: String,
    #[serde(default, deserialize_with = "null_string")]
    pub first_air_date: String,
    #[serde(default, deserialize_with = "null_string")]
    pub last_air_date: String,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub backdrop_path: String,
    #[serde(default)]
    pub number_of_episodes: i32,
    #[serde(default)]
    pub number_of_seasons: i32,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub vote_count: i32,
    #[serde(default)]
    pub popularity: f64,
    /// TMDB field `"type"` e.g. Scripted, Documentary, etc.
    #[serde(rename = "type", default, deserialize_with = "null_string")]
    pub series_type: String,
    #[serde(default)]
    pub episode_run_time: Vec<i32>,
    #[serde(default, deserialize_with = "null_string")]
    pub status: String,
    #[serde(default)]
    pub in_production: bool,
    #[serde(default, deserialize_with = "null_string")]
    pub original_language: String,
    #[serde(default)]
    pub genres: Vec<Genre>,
    #[serde(default)]
    pub created_by: Vec<CreatedByPerson>,
    #[serde(default)]
    pub seasons: Vec<Season>,
    #[serde(default)]
    pub networks: Vec<TvNetwork>,
    #[serde(default)]
    pub origin_country: Vec<String>,
    #[serde(default)]
    pub spoken_languages: Vec<SpokenLanguage>,
    #[serde(default)]
    pub last_episode_to_air: Option<TvEpisodeAirRef>,
    #[serde(default)]
    pub next_episode_to_air: Option<TvEpisodeAirRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct EpisodeGuestStar {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub character: String,
    #[serde(default, deserialize_with = "null_string")]
    pub profile_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct EpisodeCrewCredit {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub job: String,
    #[serde(default, deserialize_with = "null_string")]
    pub department: String,
    #[serde(default, deserialize_with = "null_string")]
    pub profile_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Episode {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub air_date: String,
    #[serde(default)]
    pub episode_number: i32,
    #[serde(default)]
    pub season_number: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub still_path: String,
    #[serde(default)]
    pub runtime: i32,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub vote_count: i32,
    #[serde(default)]
    pub guest_stars: Vec<EpisodeGuestStar>,
    #[serde(default)]
    pub crew: Vec<EpisodeCrewCredit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TVSeasonDetails {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub air_date: String,
    #[serde(default)]
    pub episodes: Vec<Episode>,
    #[serde(default)]
    pub episode_count: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default)]
    pub season_number: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TVEpisodeImages {
    #[serde(default)]
    pub id: i32,
    #[serde(default)]
    pub stills: Vec<ImageInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovieSearchResult {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub title: String,
    #[serde(default, deserialize_with = "null_string")]
    pub original_title: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub backdrop_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub release_date: String,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
struct MovieSearchResponse {
    #[serde(default)]
    page: i32,
    #[serde(default)]
    results: Vec<MovieSearchResult>,
    #[serde(default)]
    total_pages: i32,
    #[serde(default)]
    total_results: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TVSearchResult {
    #[serde(default)]
    pub id: i32,
    #[serde(default, deserialize_with = "null_string")]
    pub name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub original_name: String,
    #[serde(default, deserialize_with = "null_string")]
    pub overview: String,
    #[serde(default, deserialize_with = "null_string")]
    pub poster_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub backdrop_path: String,
    #[serde(default, deserialize_with = "null_string")]
    pub first_air_date: String,
    #[serde(default)]
    pub vote_average: f64,
    #[serde(default)]
    pub genre_ids: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
struct TVSearchResponse {
    #[serde(default)]
    page: i32,
    #[serde(default)]
    results: Vec<TVSearchResult>,
    #[serde(default)]
    total_pages: i32,
    #[serde(default)]
    total_results: i32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_year_like_numbers_inside_titles() {
        for title in ["1917", "2001 A Space Odyssey", "Show 12001 Adventure"] {
            assert_eq!(clean_query_with_year(title), (title.to_string(), None));
        }
    }

    #[test]
    fn strips_trailing_year_from_query() {
        let (query, year) = clean_query_with_year("Alien 1979");
        assert_eq!(query, "Alien");
        assert_eq!(year.as_deref(), Some("1979"));
    }

    #[test]
    fn tv_search_response_accepts_nullable_strings() {
        let response: TVSearchResponse = serde_json::from_value(json!({
            "page": 1,
            "results": [{
                "id": 46260,
                "name": "Naruto",
                "original_name": null,
                "overview": null,
                "poster_path": null,
                "backdrop_path": null,
                "first_air_date": null,
                "vote_average": 8.3
            }],
            "total_pages": 1,
            "total_results": 1
        }))
        .unwrap();

        let result = &response.results[0];
        assert_eq!(result.name, "Naruto");
        assert_eq!(result.original_name, "");
        assert_eq!(result.poster_path, "");
        assert_eq!(result.first_air_date, "");
    }

    #[test]
    fn movie_search_response_accepts_nullable_strings() {
        let response: MovieSearchResponse = serde_json::from_value(json!({
            "page": 1,
            "results": [{
                "id": 372058,
                "title": "Your Name.",
                "original_title": null,
                "overview": null,
                "poster_path": null,
                "backdrop_path": null,
                "release_date": null,
                "vote_average": 8.5
            }],
            "total_pages": 1,
            "total_results": 1
        }))
        .unwrap();

        let result = &response.results[0];
        assert_eq!(result.title, "Your Name.");
        assert_eq!(result.original_title, "");
        assert_eq!(result.release_date, "");
    }

    #[test]
    fn movie_details_read_optional_imdb_id() {
        let with_id: MovieDetails =
            serde_json::from_value(json!({"id": 1, "imdb_id": "tt0111161"})).unwrap();
        let null_id: MovieDetails =
            serde_json::from_value(json!({"id": 2, "imdb_id": null})).unwrap();
        assert_eq!(with_id.imdb_id, "tt0111161");
        assert_eq!(null_id.imdb_id, "");
    }

    #[test]
    fn episode_external_ids_key_nests_under_show_cache() {
        assert_eq!(
            episode_external_ids_key(97546, 2, 1),
            format!("tv_97546_{}", episode_external_ids_subkey(2, 1))
        );
    }

    #[test]
    fn season_details_accept_nullable_strings() {
        let season: TVSeasonDetails = serde_json::from_value(json!({
            "id": 12,
            "air_date": null,
            "episodes": [{
                "id": 34,
                "name": null,
                "overview": null,
                "air_date": null,
                "episode_number": 142,
                "season_number": 3,
                "still_path": null
            }],
            "name": null,
            "overview": null,
            "season_number": 3,
            "poster_path": null
        }))
        .unwrap();

        assert_eq!(season.air_date, "");
        assert_eq!(season.name, "");
        assert_eq!(season.poster_path, "");
        assert_eq!(season.episodes[0].name, "");
        assert_eq!(season.episodes[0].still_path, "");
    }

    #[test]
    fn format_ymd_matches_known_dates() {
        assert_eq!(format_ymd_from_unix_days(0), "1970-01-01");
        assert_eq!(format_ymd_from_unix_days(19_723), "2024-01-01");
        assert_eq!(format_ymd_from_unix_days(19_782), "2024-02-29");
    }

    #[test]
    fn discover_browse_params_handle_decade_year_genre_and_upcoming() {
        let q = DiscoverBrowseQuery {
            is_tv: false,
            decade: 2020,
            year: 0,
            genre_id: 878,
            sort: "pop-month".into(),
            search: String::new(),
            page: 1,
        };
        let params = build_discover_browse_params(&q, 20_500);
        assert!(params.contains(&("primary_release_date.gte", "2020-01-01".into())));
        assert!(params.contains(&("primary_release_date.lte", "2029-12-31".into())));
        assert!(params.contains(&("with_genres", "878".into())));
        assert!(params.contains(&("sort_by", "popularity.desc".into())));
        assert!(params.contains(&("vote_count.gte", "100".into())));

        let tv_q = DiscoverBrowseQuery {
            is_tv: true,
            decade: 2020,
            year: 2024,
            genre_id: 878,
            sort: "date-new".into(),
            search: String::new(),
            page: 1,
        };
        let tv_params = build_discover_browse_params(&tv_q, 20_500);
        assert!(tv_params.contains(&("first_air_date.gte", "2024-01-01".into())));
        assert!(tv_params.contains(&("first_air_date.lte", "2024-12-31".into())));
        assert!(tv_params.contains(&("with_genres", "10765".into())));
        assert!(tv_params.contains(&("sort_by", "first_air_date.desc".into())));

        let upcoming = DiscoverBrowseQuery {
            is_tv: false,
            decade: -1,
            year: 0,
            genre_id: 0,
            sort: "pop-month".into(),
            search: String::new(),
            page: 1,
        };
        let up_params = build_discover_browse_params(&upcoming, 19_723);
        assert!(up_params.contains(&("primary_release_date.gte", "2024-01-02".into())));
        assert!(!up_params.iter().any(|(k, _)| *k == "vote_count.gte"));
    }
}
