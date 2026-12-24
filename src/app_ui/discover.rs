//! Discover ("What's New") bridge: switches between TMDB (`/discover`, `/trending`,
//! `/search`) and MDBList (`/catalog`, `/search`, `/tmdb/{movie|show}/{id}`),
//! caches poster/backdrop artwork, surfaces multi-platform ratings (MDBList, IMDb,
//! Rotten Tomatoes, Metacritic, Letterboxd, TMDb, Trakt, MAL, etc.), and powers
//! the Discover Details modal with live metadata, streaming providers, and links.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::metadata::mdblist::{MDBListAPI, MdbListBrowseEntry, MdbListBrowsePage, MdbListRating};
use crate::metadata::tmdb::{
    DiscoverBrowsePage, DiscoverBrowseQuery, DiscoverChartEntry, MovieDetails, TVSeasonDetails,
    TVSeriesDetails, TMDBAPI,
};
use crate::putio::types::{DirectoryNode, UnifiedDirectoryTree};
use crate::putio::watchlist::MediaKind;
use crate::storage::config::ConfigStore;
use crate::storage::imdb_store::ImdbStore;
use crate::storage::matched_store::{MatchedData, MatchedStore};
use crate::storage::tmdb_store::{TMDBCache, TMDBStore};
use crate::sync::watchlist_sync::WatchlistSyncService;
use crate::{AppWindow, DiscoverDetailItem, DiscoverItem, RatingBadge};

use super::media::{
    download_backdrop_hd, download_posters, load_cached_backdrop, load_cached_poster,
};
use super::ratings::compact_votes;
use super::{Services, UiState};

const PROVIDER_TMDB: i32 = 0;
const PROVIDER_MDBLIST: i32 = 1;

/// Provider to show until the user picks one: whichever has a key, MDBList first.
fn default_provider(has_mdblist: bool, has_tmdb: bool) -> i32 {
    if !has_mdblist && has_tmdb {
        PROVIDER_TMDB
    } else {
        PROVIDER_MDBLIST
    }
}

/// Adds MDBList's ratings to titles that TMDB listed.
fn add_mdblist_ratings(entries: &mut [CachedEntry], info: Vec<MdbListBrowseEntry>) {
    let mut by_id: HashMap<(i32, bool), MdbListBrowseEntry> = info
        .into_iter()
        .map(|e| ((e.tmdb_id, e.is_tv), e))
        .collect();
    for entry in entries {
        if let Some(full) = by_id.remove(&(entry.tmdb_id, entry.is_tv)) {
            entry.imdb_id = full.imdb_id;
            entry.certification = full.certification;
            entry.score = full.score;
            entry.ratings = full.ratings;
        }
    }
}

struct PageOutcome {
    entries: Vec<CachedEntry>,
    page: i32,
    total_pages: i32,
    mdblist_cursor: Option<String>,
    official_list: bool,
    /// Listed by TMDB while MDBList is selected, because of its catalog limit.
    tmdb_filled: bool,
    has_more: bool,
    total_results: i32,
}

impl From<MdbListBrowsePage> for PageOutcome {
    fn from(p: MdbListBrowsePage) -> Self {
        Self {
            entries: p.entries.into_iter().map(CachedEntry::from).collect(),
            page: 0,
            total_pages: 0,
            has_more: p.has_more && p.next_cursor.is_some(),
            mdblist_cursor: p.next_cursor,
            official_list: p.official_list,
            tmdb_filled: false,
            total_results: p.total_results,
        }
    }
}

impl From<DiscoverBrowsePage> for PageOutcome {
    fn from(p: DiscoverBrowsePage) -> Self {
        Self {
            entries: p.results.into_iter().map(CachedEntry::from).collect(),
            page: p.page,
            total_pages: p.total_pages,
            mdblist_cursor: None,
            official_list: false,
            tmdb_filled: false,
            has_more: p.page > 0 && p.page < p.total_pages,
            total_results: p.total_results,
        }
    }
}

/// TMDB's closest ranking to an MDBList browse, rated by MDBList.
async fn tmdb_fill(
    handles: &DiscoverHandles,
    query: &DiscoverBrowseQuery,
) -> anyhow::Result<PageOutcome> {
    let tmdb_query = DiscoverBrowseQuery {
        sort: sort_for_provider(&query.sort, PROVIDER_TMDB).to_string(),
        ..query.clone()
    };
    let mut page: PageOutcome = handles.tmdb_api.discover_browse(&tmdb_query).await?.into();
    page.tmdb_filled = true;
    let ids: Vec<i32> = page.entries.iter().map(|e| e.tmdb_id).collect();
    match handles.mdblist_api.batch_tmdb_info(&ids, query.is_tv).await {
        Ok(info) => add_mdblist_ratings(&mut page.entries, info),
        Err(e) => tracing::warn!("MDBList ratings for TMDB results: {e}"),
    }
    Ok(page)
}

async fn mdblist_page(
    handles: &DiscoverHandles,
    query: &DiscoverBrowseQuery,
    cursor: Option<&str>,
    official_list: bool,
    next_page: i32,
    can_fill: bool,
) -> anyhow::Result<PageOutcome> {
    let mut result = handles
        .mdblist_api
        .discover_browse(query, cursor, official_list)
        .await;
    // A cursor belongs to one result set, so only a first page can change source.
    if cursor.is_none()
        && !official_list
        && result.as_ref().is_err_and(MDBListAPI::is_catalog_limit)
    {
        if can_fill {
            match tmdb_fill(handles, query).await {
                Ok(page) => return Ok(page),
                Err(e) => tracing::warn!("TMDB fill for the MDBList catalog limit: {e}"),
            }
        }
        result = handles.mdblist_api.discover_browse(query, None, true).await;
    }
    let mut page: PageOutcome = result?.into();
    page.page = next_page;
    page.total_pages = if page.has_more {
        next_page + 1
    } else {
        next_page
    };
    Ok(page)
}

/// Swaps a sort the provider does not offer for its nearest equivalent.
fn sort_for_provider(sort: &str, provider: i32) -> &str {
    if provider == PROVIDER_TMDB {
        match sort {
            "mdb-digital" => "date-new",
            "mdb-imdb-pop" => "pop-month",
            s if s.starts_with("mdb-") => "rate-high",
            s => s,
        }
    } else {
        match sort {
            "rate-high" | "pop-month" | "pop-week" | "pop-year" | "pop-all" | "len-short"
            | "len-long" => "mdb-score",
            s => s,
        }
    }
}

fn show_provider(app: &AppWindow, provider: i32) {
    if app.get_discover_provider() == provider {
        return;
    }
    let sort = app.get_discover_sort();
    app.set_discover_provider(provider);
    app.set_discover_sort(sort_for_provider(&sort, provider).into());
}

#[derive(Clone)]
struct DiscoverHandles {
    tmdb_api: Arc<TMDBAPI>,
    mdblist_api: Arc<MDBListAPI>,
    tree: Arc<RwLock<UnifiedDirectoryTree>>,
    matched_store: Arc<MatchedStore>,
    tmdb_store: Arc<TMDBStore>,
    imdb_store: Arc<ImdbStore>,
    watchlist_sync: Arc<WatchlistSyncService>,
    config: Arc<ConfigStore>,
    rt: Arc<tokio::runtime::Runtime>,
}

#[derive(Clone, Default)]
struct CachedEntry {
    tmdb_id: i32,
    imdb_id: String,
    is_tv: bool,
    title: String,
    year: String,
    poster_path: String,
    backdrop_path: String,
    overview: String,
    genres: String,
    vote_average: f64,
    vote_count: i32,
    certification: String,
    score: i32,
    ratings: Vec<MdbListRating>,
}

impl From<DiscoverChartEntry> for CachedEntry {
    fn from(e: DiscoverChartEntry) -> Self {
        let is_tv = e.is_tv();
        let title = e.display_title().trim().to_string();
        let year = e.release_year().to_string();
        let genres = tmdb_genre_names(&e.genre_ids);
        Self {
            tmdb_id: e.id,
            imdb_id: String::new(),
            is_tv,
            title,
            year,
            poster_path: e.poster_path,
            backdrop_path: e.backdrop_path,
            overview: e.overview.trim().to_string(),
            genres,
            vote_average: e.vote_average,
            vote_count: e.vote_count,
            certification: String::new(),
            score: 0,
            ratings: Vec::new(),
        }
    }
}

impl From<MdbListBrowseEntry> for CachedEntry {
    fn from(e: MdbListBrowseEntry) -> Self {
        let genres = e
            .genres
            .iter()
            .take(2)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let tmdb_val = e
            .ratings
            .iter()
            .find(|r| r.source == "tmdb")
            .and_then(|r| r.value.parse::<f64>().ok())
            .unwrap_or(0.0);
        let tmdb_votes = e
            .ratings
            .iter()
            .find(|r| r.source == "tmdb")
            .map(|r| r.votes as i32)
            .unwrap_or(0);
        Self {
            tmdb_id: e.tmdb_id,
            imdb_id: e.imdb_id,
            is_tv: e.is_tv,
            title: e.title,
            year: if e.year > 0 {
                e.year.to_string()
            } else {
                String::new()
            },
            poster_path: e.poster_path,
            backdrop_path: e.backdrop_path,
            overview: e.overview,
            genres,
            vote_average: tmdb_val,
            vote_count: tmdb_votes,
            certification: e.certification,
            score: e.score,
            ratings: e.ratings,
        }
    }
}

#[derive(Clone, Default)]
struct CachedDiscover {
    entries: Vec<CachedEntry>,
    loaded_key: Option<(i32, DiscoverBrowseQuery)>,
    provider: i32,
    page: i32,
    total_pages: i32,
    mdblist_cursor: Option<String>,
    official_list: bool,
    tmdb_filled: bool,
    has_more: bool,
    total_results: i32,
    remote_search_active: bool,
    library_ids: Option<(HashSet<i32>, HashSet<i32>)>,
}

pub(crate) fn tmdb_genre_names(ids: &[i32]) -> String {
    let mut out: Vec<&'static str> = Vec::new();
    for &id in ids {
        let name = match id {
            28 => Some("Action"),
            12 => Some("Adventure"),
            16 => Some("Animation"),
            35 => Some("Comedy"),
            80 => Some("Crime"),
            99 => Some("Documentary"),
            18 => Some("Drama"),
            10751 => Some("Family"),
            14 => Some("Fantasy"),
            36 => Some("History"),
            27 => Some("Horror"),
            10402 => Some("Music"),
            9648 => Some("Mystery"),
            10749 => Some("Romance"),
            878 => Some("Sci-Fi"),
            10770 => Some("TV Movie"),
            53 => Some("Thriller"),
            10752 => Some("War"),
            37 => Some("Western"),
            10759 => Some("Action & Adventure"),
            10762 => Some("Kids"),
            10763 => Some("News"),
            10764 => Some("Reality"),
            10765 => Some("Sci-Fi & Fantasy"),
            10766 => Some("Soap"),
            10767 => Some("Talk"),
            10768 => Some("War & Politics"),
            _ => None,
        };
        if let Some(label) = name {
            if !out.contains(&label) {
                out.push(label);
                if out.len() >= 2 {
                    break;
                }
            }
        }
    }
    out.join(", ")
}

fn format_vote_count(count: i32) -> String {
    if count > 0 {
        compact_votes(count as u64)
    } else {
        String::new()
    }
}

fn format_runtime_mins(mins: i32) -> String {
    if mins <= 0 {
        return String::new();
    }
    let h = mins / 60;
    let m = mins % 60;
    if h > 0 && m > 0 {
        format!("{h}h {m}m")
    } else if h > 0 {
        format!("{h}h")
    } else {
        format!("{m}m")
    }
}

fn format_short_date(raw: &str) -> String {
    let date_part = raw.get(..10).unwrap_or(raw);
    let mut parts = date_part.split('-');
    let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) else {
        return raw.to_string();
    };
    let month = match m {
        "01" => "Jan",
        "02" => "Feb",
        "03" => "Mar",
        "04" => "Apr",
        "05" => "May",
        "06" => "Jun",
        "07" => "Jul",
        "08" => "Aug",
        "09" => "Sep",
        "10" => "Oct",
        "11" => "Nov",
        "12" => "Dec",
        _ => return raw.to_string(),
    };
    let day = d.trim_start_matches('0');
    if day.is_empty() {
        format!("{month} {y}")
    } else {
        format!("{month} {day}, {y}")
    }
}

fn tint_for_id(id: i32) -> (Color, Color) {
    const PALETTE: &[(u8, u8, u8)] = &[
        (36, 28, 62), // deep violet
        (24, 40, 58), // midnight slate
        (24, 48, 46), // deep teal
        (54, 30, 42), // dark plum
        (46, 36, 24), // dark bronze
        (30, 34, 56), // dark indigo
    ];
    let idx = (id.unsigned_abs() as usize) % PALETTE.len();
    let (r, g, b) = PALETTE[idx];
    (
        Color::from_rgb_u8(r, g, b),
        Color::from_rgb_u8(232, 232, 242),
    )
}

fn current_year_utc() -> i32 {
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
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }) as i32
}

fn collect_tree_file_ids(node: &DirectoryNode, ids: &mut HashSet<String>) {
    for file in &node.files {
        ids.insert(file.id.to_string());
    }
    for child in &node.children {
        collect_tree_file_ids(child, ids);
    }
}

fn library_tmdb_ids_from_snapshots(
    existing_file_ids: &HashSet<String>,
    matched: &MatchedData,
    cache: &TMDBCache,
) -> (HashSet<i32>, HashSet<i32>) {
    let mut movies = HashSet::new();
    let mut tv = HashSet::new();

    for (file_id, &movie_id) in &matched.movies {
        if movie_id <= 0 || !existing_file_ids.contains(file_id) {
            continue;
        }
        let Some(sub) = cache.movies.get(&movie_id.to_string()) else {
            continue;
        };
        let preferred = sub.get("details_en-US").or_else(|| {
            sub.keys()
                .find(|k| k.starts_with("details_"))
                .and_then(|k| sub.get(k))
        });
        if let Some(entry) = preferred {
            if serde_json::from_value::<MovieDetails>(entry.data.clone()).is_ok() {
                movies.insert(movie_id);
            }
        }
    }

    let live_tv_episode_ids: HashSet<i32> = matched
        .tv
        .iter()
        .filter(|(file_id, &ep_id)| {
            ep_id > 0
                && existing_file_ids.contains(file_id.as_str())
                && matched.tv_source.get(file_id.as_str()).map(|s| s.as_str()) != Some("tvmaze")
        })
        .map(|(_, &ep_id)| ep_id)
        .collect();

    if !live_tv_episode_ids.is_empty() {
        for (series_key, sub) in &cache.tv {
            let Ok(series_id) = series_key.parse::<i32>() else {
                continue;
            };
            if series_id <= 0 {
                continue;
            }
            let preferred = sub.get("details_en-US").or_else(|| {
                sub.keys()
                    .find(|k| k.starts_with("details_"))
                    .and_then(|k| sub.get(k))
            });
            let has_series_details = preferred
                .is_some_and(|e| serde_json::from_value::<TVSeriesDetails>(e.data.clone()).is_ok());
            if !has_series_details {
                continue;
            }
            let has_live_episode = sub.iter().any(|(key, entry)| {
                if !key.starts_with("season_") {
                    return false;
                }
                serde_json::from_value::<TVSeasonDetails>(entry.data.clone()).is_ok_and(|season| {
                    season
                        .episodes
                        .iter()
                        .any(|ep| live_tv_episode_ids.contains(&ep.id))
                })
            });
            if has_live_episode {
                tv.insert(series_id);
            }
        }
    }

    (movies, tv)
}

fn library_tmdb_ids(handles: &DiscoverHandles) -> (HashSet<i32>, HashSet<i32>) {
    let mut existing_file_ids = HashSet::new();
    {
        let tree_guard = handles.tree.read().unwrap();
        collect_tree_file_ids(&tree_guard.root, &mut existing_file_ids);
    }
    if existing_file_ids.is_empty() {
        return (HashSet::new(), HashSet::new());
    }
    let Ok(matched) = handles.matched_store.get_matched_snapshot() else {
        return (HashSet::new(), HashSet::new());
    };
    let Ok(cache) = handles.tmdb_store.get_cache_snapshot() else {
        return (HashSet::new(), HashSet::new());
    };
    library_tmdb_ids_from_snapshots(&existing_file_ids, &matched, &cache)
}

fn watchlist_key_set(handles: &DiscoverHandles) -> HashSet<(i32, bool)> {
    handles
        .watchlist_sync
        .visible_entries()
        .into_iter()
        .map(|e| (e.tmdb_id, e.kind == MediaKind::Tv))
        .collect()
}

fn ratings_to_model(ratings: &[MdbListRating]) -> ModelRc<RatingBadge> {
    let items: Vec<RatingBadge> = ratings
        .iter()
        .map(|r| RatingBadge {
            source: r.source.clone().into(),
            label: r.label.clone().into(),
            short_label: r.short_label.clone().into(),
            value: r.value.clone().into(),
            scale: r.scale.clone().into(),
            votes: if r.votes > 0 {
                format!("{} votes", compact_votes(r.votes)).into()
            } else {
                "".into()
            },
            url: r.url.clone().into(),
            tone: r.tone,
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn build_ratings_summary(ratings: &[MdbListRating]) -> String {
    ratings
        .iter()
        .filter(|r| r.source != "mdblist")
        .take(3)
        .map(|r| format!("{} {}", r.short_label, r.value))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn preferred_mdblist_badge(entry: &CachedEntry, sort: &str) -> String {
    let preferred_source = match sort {
        "mdb-imdb" | "mdb-imdb-votes" | "mdb-imdb-pop" => Some("imdb"),
        "mdb-rt" => Some("tomatoes"),
        "mdb-rt-aud" => Some("tomatoesaudience"),
        "mdb-meta" => Some("metacritic"),
        "mdb-lb" => Some("letterboxd"),
        _ => None,
    };
    if let Some(src) = preferred_source {
        if let Some(r) = entry.ratings.iter().find(|r| r.source == src) {
            return format!("{} {}", r.short_label, r.value);
        }
    }
    if entry.score > 0 {
        return format!("★ {}%", entry.score);
    }
    if let Some(r) = entry.ratings.first() {
        return format!("{} {}", r.short_label, r.value);
    }
    String::new()
}

fn current_browse_query(app: &AppWindow, include_search: bool, page: i32) -> DiscoverBrowseQuery {
    let mut query = DiscoverBrowseQuery {
        is_tv: app.get_discover_is_tv(),
        decade: app.get_discover_decade(),
        year: app.get_discover_year(),
        genre_id: app.get_discover_genre_id(),
        sort: app.get_discover_sort().to_string(),
        search: if include_search {
            app.get_discover_query().trim().to_string()
        } else {
            String::new()
        },
        page,
    };
    // Search covers every title; the filters apply to browsing only.
    if !query.search.is_empty() {
        query.decade = 0;
        query.year = 0;
        query.genre_id = 0;
    }
    query
}

/// What "Find torrents" searches for: the title, plus the release year when known.
fn torrent_query(title: &str, year: &str) -> String {
    if year.is_empty() {
        title.to_string()
    } else {
        format!("{title} {year}")
    }
}

#[allow(clippy::too_many_arguments)]
fn build_item(
    entry: &CachedEntry,
    provider: i32,
    active_sort: &str,
    upcoming_mode: bool,
    now_year: i32,
    watchlist_keys: &HashSet<(i32, bool)>,
    library_movies: &HashSet<i32>,
    library_tv: &HashSet<i32>,
    missing_posters: &mut Vec<String>,
) -> DiscoverItem {
    let is_tv = entry.is_tv;
    let title = entry.title.trim();
    let year = entry.year.as_str();
    let year_num = year.parse::<i32>().unwrap_or(0);
    let rating = if entry.vote_average > 0.05 {
        format!("{:.1}", entry.vote_average)
    } else if entry.score > 0 {
        format!("{}%", entry.score)
    } else {
        entry
            .ratings
            .first()
            .map(|r| r.value.clone())
            .unwrap_or_default()
    };
    let in_library = if is_tv {
        library_tv.contains(&entry.tmdb_id)
    } else {
        library_movies.contains(&entry.tmdb_id)
    };

    let mdb_badge = if provider == PROVIDER_MDBLIST {
        preferred_mdblist_badge(entry, active_sort)
    } else {
        String::new()
    };

    let badge = if upcoming_mode || year_num > now_year {
        "Upcoming".to_string()
    } else if in_library {
        "In library".to_string()
    } else if !mdb_badge.is_empty() {
        mdb_badge
    } else if !rating.is_empty() {
        format!("★ {rating}")
    } else if year_num == now_year {
        "New".to_string()
    } else {
        String::new()
    };

    let mut meta_parts: Vec<String> = Vec::new();
    meta_parts.push(if is_tv { "TV" } else { "Movie" }.to_string());
    if !year.is_empty() {
        meta_parts.push(year.to_string());
    }
    if !entry.genres.is_empty() {
        meta_parts.push(entry.genres.clone());
    }
    let subtitle = meta_parts.join(" · ");

    let query = torrent_query(title, year);
    let (tint, ink) = tint_for_id(entry.tmdb_id);

    let poster = if entry.poster_path.is_empty() {
        Default::default()
    } else if let Some(img) = load_cached_poster(&entry.poster_path) {
        img
    } else {
        missing_posters.push(entry.poster_path.clone());
        Default::default()
    };

    let ratings_summary = build_ratings_summary(&entry.ratings);

    DiscoverItem {
        tmdb_id: entry.tmdb_id,
        title: title.into(),
        is_tv,
        year: year.into(),
        rating: rating.into(),
        badge: badge.into(),
        channel: if is_tv { "TV" } else { "Movie" }.into(),
        subtitle: subtitle.into(),
        overview: entry.overview.trim().into(),
        bucket: if upcoming_mode { "upcoming" } else { "browse" }.into(),
        query: query.into(),
        tint,
        ink,
        in_watchlist: watchlist_keys.contains(&(entry.tmdb_id, is_tv)),
        in_library,
        poster,
        backdrop: Default::default(),
        genres: entry.genres.clone().into(),
        vote_count: format_vote_count(entry.vote_count).into(),
        certification: entry.certification.clone().into(),
        ratings_summary: ratings_summary.into(),
        ratings: ratings_to_model(&entry.ratings),
    }
}

fn apply_discover_models(
    app: &AppWindow,
    cached: &mut CachedDiscover,
    handles: &DiscoverHandles,
    reuse_library: bool,
) -> Vec<String> {
    let watchlist_keys = watchlist_key_set(handles);
    if !reuse_library || cached.library_ids.is_none() {
        cached.library_ids = Some(library_tmdb_ids(handles));
    }
    let (library_movies, library_tv) = cached.library_ids.as_ref().expect("set above");
    let upcoming_mode = !cached.remote_search_active && app.get_discover_decade() < 0;
    let active_sort = app.get_discover_sort().to_string();
    let now_year = current_year_utc();
    let local_filter = if cached.remote_search_active {
        String::new()
    } else {
        app.get_discover_query().trim().to_ascii_lowercase()
    };

    let mut missing_posters = Vec::new();
    let items: Vec<DiscoverItem> = cached
        .entries
        .iter()
        .map(|entry| {
            build_item(
                entry,
                cached.provider,
                &active_sort,
                upcoming_mode,
                now_year,
                &watchlist_keys,
                library_movies,
                library_tv,
                &mut missing_posters,
            )
        })
        .filter(|item| {
            if local_filter.is_empty() {
                return true;
            }
            item.title.to_ascii_lowercase().contains(&local_filter)
                || item.genres.to_ascii_lowercase().contains(&local_filter)
                || item.year.to_ascii_lowercase().contains(&local_filter)
                || item.overview.to_ascii_lowercase().contains(&local_filter)
        })
        .collect();

    app.set_discover_whats_new_items(ModelRc::new(VecModel::from(items)));
    app.set_discover_total_results(cached.total_results);
    app.set_discover_official_list(cached.official_list);
    app.set_discover_tmdb_filled(cached.tmdb_filled);
    app.set_discover_has_more(cached.has_more && local_filter.is_empty());

    // Keep open detail modal's watchlist and library badges synced too.
    let mut detail = app.get_discover_detail();
    if detail.open && detail.tmdb_id > 0 {
        let now_saved = watchlist_keys.contains(&(detail.tmdb_id, detail.is_tv));
        let now_in_lib = if detail.is_tv {
            library_tv.contains(&detail.tmdb_id)
        } else {
            library_movies.contains(&detail.tmdb_id)
        };
        if detail.in_watchlist != now_saved || detail.in_library != now_in_lib {
            detail.in_watchlist = now_saved;
            detail.in_library = now_in_lib;
            app.set_discover_detail(detail);
        }
    }

    let mut seen_paths = HashSet::new();
    missing_posters.retain(|p| seen_paths.insert(p.clone()));
    missing_posters
}

fn spawn_poster_fetch(
    app: &AppWindow,
    missing_posters: Vec<String>,
    gen: u64,
    cached: Arc<Mutex<CachedDiscover>>,
    generation: Arc<AtomicU64>,
    handles: DiscoverHandles,
) {
    if missing_posters.is_empty() {
        return;
    }
    let weak = app.as_weak();
    let rt = handles.rt.clone();
    rt.spawn(async move {
        download_posters(missing_posters).await;
        let _ = weak.upgrade_in_event_loop(move |app| {
            if generation.load(Ordering::SeqCst) != gen {
                return;
            }
            let mut guard = cached.lock().unwrap();
            if guard.loaded_key.is_some() {
                let _ = apply_discover_models(&app, &mut guard, &handles, true);
            }
        });
    });
}

fn run_browse_fetch(
    app: &AppWindow,
    force: bool,
    append: bool,
    include_search: bool,
    cached: Arc<Mutex<CachedDiscover>>,
    generation: Arc<AtomicU64>,
    handles: DiscoverHandles,
) {
    let has_tmdb = handles.tmdb_api.active_key_source_label().is_some();
    let has_mdblist = handles.mdblist_api.active_key_source_label().is_some();
    app.set_discover_has_tmdb_key(has_tmdb);
    app.set_discover_has_mdblist_key(has_mdblist);

    if handles.config.discover_provider().is_none() {
        show_provider(app, default_provider(has_mdblist, has_tmdb));
    }
    let provider = app.get_discover_provider();
    let has_active_key = if provider == PROVIDER_MDBLIST {
        has_mdblist
    } else {
        has_tmdb
    };

    if !has_active_key {
        generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut guard = cached.lock().unwrap();
            *guard = CachedDiscover::default();
        }
        app.set_discover_loading(false);
        app.set_discover_loading_more(false);
        app.set_discover_error("".into());
        app.set_discover_whats_new_items(ModelRc::new(VecModel::from(Vec::<DiscoverItem>::new())));
        app.set_discover_total_results(0);
        app.set_discover_has_more(false);
        app.set_discover_official_list(false);
        app.set_discover_tmdb_filled(false);
        return;
    }

    let (next_page, next_cursor, official_list, tmdb_filled, loaded_query) = if append {
        let guard = cached.lock().unwrap();
        if guard.provider != provider
            || !guard.has_more
            || app.get_discover_loading()
            || app.get_discover_loading_more()
        {
            return;
        }
        let Some((_, loaded)) = guard.loaded_key.clone() else {
            return;
        };
        if provider == PROVIDER_MDBLIST && !guard.tmdb_filled {
            if guard.mdblist_cursor.is_none() {
                return;
            }
            (
                guard.page + 1,
                guard.mdblist_cursor.clone(),
                guard.official_list,
                false,
                Some(loaded),
            )
        } else {
            if guard.page <= 0 || guard.page >= guard.total_pages {
                return;
            }
            (guard.page + 1, None, false, guard.tmdb_filled, Some(loaded))
        }
    } else {
        (1, None, false, false, None)
    };

    let query = match loaded_query {
        Some(loaded) => DiscoverBrowseQuery {
            page: next_page,
            ..loaded
        },
        None => current_browse_query(app, include_search, next_page),
    };
    if !append {
        app.set_discover_search_active(!query.search.is_empty());
    }
    let key = (
        provider,
        DiscoverBrowseQuery {
            page: 1,
            ..query.clone()
        },
    );

    if !force && !append {
        let mut guard = cached.lock().unwrap();
        if guard.loaded_key.as_ref() == Some(&key) {
            let missing = apply_discover_models(app, &mut guard, &handles, false);
            drop(guard);
            let gen = generation.load(Ordering::SeqCst);
            spawn_poster_fetch(app, missing, gen, cached, generation, handles);
            return;
        }
    }

    let gen = generation.fetch_add(1, Ordering::SeqCst) + 1;
    if append {
        app.set_discover_loading_more(true);
    } else {
        app.set_discover_loading(true);
        app.set_discover_loading_more(false);
    }
    app.set_discover_error("".into());

    let weak = app.as_weak();
    let rt = handles.rt.clone();
    let remote_search = !query.search.is_empty();
    rt.spawn(async move {
        let res: anyhow::Result<PageOutcome> = if tmdb_filled {
            tmdb_fill(&handles, &query).await
        } else if provider == PROVIDER_MDBLIST {
            mdblist_page(
                &handles,
                &query,
                next_cursor.as_deref(),
                official_list,
                next_page,
                has_tmdb,
            )
            .await
        } else {
            handles
                .tmdb_api
                .discover_browse(&query)
                .await
                .map(PageOutcome::from)
        };

        let _ = weak.upgrade_in_event_loop(move |app| {
            if generation.load(Ordering::SeqCst) != gen {
                return;
            }
            app.set_discover_loading(false);
            app.set_discover_loading_more(false);
            match res {
                Ok(page_res) => {
                    let missing = {
                        let mut guard = cached.lock().unwrap();
                        if append && guard.loaded_key.as_ref() == Some(&key) {
                            let mut seen: HashSet<(i32, bool)> =
                                guard.entries.iter().map(|e| (e.tmdb_id, e.is_tv)).collect();
                            for entry in page_res.entries {
                                if seen.insert((entry.tmdb_id, entry.is_tv)) {
                                    guard.entries.push(entry);
                                }
                            }
                        } else {
                            guard.entries = page_res.entries;
                            guard.loaded_key = Some(key);
                        }
                        guard.provider = provider;
                        guard.page = page_res.page;
                        guard.total_pages = page_res.total_pages;
                        guard.mdblist_cursor = page_res.mdblist_cursor;
                        guard.official_list = page_res.official_list;
                        guard.tmdb_filled = page_res.tmdb_filled;
                        guard.has_more = page_res.has_more;
                        guard.total_results = page_res.total_results;
                        guard.remote_search_active = remote_search;
                        apply_discover_models(&app, &mut guard, &handles, false)
                    };
                    spawn_poster_fetch(
                        &app,
                        missing,
                        gen,
                        cached.clone(),
                        generation.clone(),
                        handles.clone(),
                    );
                }
                Err(err) => {
                    let provider_name = if provider == PROVIDER_MDBLIST {
                        "MDBList"
                    } else {
                        "TMDB"
                    };
                    if !append {
                        let mut guard = cached.lock().unwrap();
                        *guard = CachedDiscover::default();
                        app.set_discover_whats_new_items(ModelRc::new(VecModel::from(Vec::<
                            DiscoverItem,
                        >::new(
                        ))));
                        app.set_discover_total_results(0);
                        app.set_discover_has_more(false);
                        app.set_discover_official_list(false);
                        app.set_discover_tmdb_filled(false);
                    }
                    app.set_discover_error(
                        format!("Could not load {provider_name} titles: {err}").into(),
                    );
                }
            }
        });
    });
}

fn strings_model(names: Vec<String>) -> ModelRc<SharedString> {
    let items: Vec<SharedString> = names.into_iter().map(SharedString::from).collect();
    ModelRc::new(VecModel::from(items))
}

#[allow(clippy::too_many_arguments)]
fn open_detail_modal(
    app: &AppWindow,
    tmdb_id: i32,
    is_tv: bool,
    title: String,
    year: String,
    rating: String,
    genres: String,
    overview: String,
    detail_gen: Arc<AtomicU64>,
    cached: Arc<Mutex<CachedDiscover>>,
    handles: DiscoverHandles,
) {
    let gen = detail_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let watchlist_keys = watchlist_key_set(&handles);
    let known_ids = cached.lock().unwrap().library_ids.clone();
    let (library_movies, library_tv) = known_ids.unwrap_or_else(|| library_tmdb_ids(&handles));
    let in_watchlist = watchlist_keys.contains(&(tmdb_id, is_tv));
    let in_library = if is_tv {
        library_tv.contains(&tmdb_id)
    } else {
        library_movies.contains(&tmdb_id)
    };
    let (tint, _) = tint_for_id(tmdb_id);

    // Grab cached paths and ratings immediately if present in current browse cache.
    let cached_hit = {
        let guard = cached.lock().unwrap();
        guard
            .entries
            .iter()
            .find(|e| e.tmdb_id == tmdb_id && e.is_tv == is_tv)
            .cloned()
    };

    let cached_poster_path = cached_hit
        .as_ref()
        .map(|e| e.poster_path.clone())
        .unwrap_or_default();
    let cached_backdrop_path = cached_hit
        .as_ref()
        .map(|e| e.backdrop_path.clone())
        .unwrap_or_default();
    let cached_votes = cached_hit.as_ref().map(|e| e.vote_count).unwrap_or(0);
    let cached_cert = cached_hit
        .as_ref()
        .map(|e| e.certification.clone())
        .unwrap_or_default();
    let cached_score = cached_hit
        .as_ref()
        .filter(|e| e.score > 0)
        .map(|e| format!("{}%", e.score))
        .unwrap_or_default();
    let cached_ratings = cached_hit
        .as_ref()
        .map(|e| e.ratings.clone())
        .unwrap_or_default();
    let cached_imdb_id = cached_hit
        .as_ref()
        .map(|e| e.imdb_id.clone())
        .unwrap_or_default();

    let poster = if !cached_poster_path.is_empty() {
        load_cached_poster(&cached_poster_path).unwrap_or_default()
    } else {
        Default::default()
    };
    let backdrop = if !cached_backdrop_path.is_empty() {
        load_cached_backdrop(&cached_backdrop_path).unwrap_or_default()
    } else {
        Default::default()
    };

    let initial_genres: Vec<String> = genres
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let query = torrent_query(&title, &year);

    let has_tmdb = handles.tmdb_api.active_key_source_label().is_some();
    let has_mdblist = handles.mdblist_api.active_key_source_label().is_some();
    let can_fetch = tmdb_id > 0 && (has_tmdb || has_mdblist);

    let initial_tmdb_rating = if rating.ends_with('%') {
        String::new()
    } else {
        rating.clone()
    };

    app.set_discover_detail(DiscoverDetailItem {
        open: true,
        loading: can_fetch,
        tmdb_id,
        is_tv,
        title: title.clone().into(),
        tagline: "".into(),
        year: year.clone().into(),
        release_date: "".into(),
        digital_release: "".into(),
        runtime: "".into(),
        status: "".into(),
        certification: cached_cert.into(),
        age_rating: "".into(),
        language: "".into(),
        country: "".into(),
        seasons: "".into(),
        episodes: "".into(),
        network: "".into(),
        studio: "".into(),
        last_episode: "".into(),
        next_episode: "".into(),
        overview: overview.clone().into(),
        genres: strings_model(initial_genres),
        genres_line: genres.clone().into(),
        streams: strings_model(Vec::new()),
        keywords: strings_model(Vec::new()),
        ratings: ratings_to_model(&cached_ratings),
        mdblist_score: cached_score.into(),
        tmdb_rating: initial_tmdb_rating.into(),
        tmdb_votes: format_vote_count(cached_votes).into(),
        imdb_rating: "".into(),
        imdb_votes: "".into(),
        imdb_id: cached_imdb_id.into(),
        trailer_url: "".into(),
        awards: "".into(),
        budget: "".into(),
        revenue: "".into(),
        trakt_url: "".into(),
        mdblist_url: "".into(),
        in_watchlist,
        in_library,
        query: query.clone().into(),
        tint,
        poster,
        backdrop,
    });

    if !can_fetch {
        return;
    }

    let weak = app.as_weak();
    let rt = handles.rt.clone();
    rt.spawn(async move {
        #[derive(Default)]
        struct TmdbPart {
            title: String,
            tagline: String,
            year: String,
            release_date: String,
            runtime: String,
            status: String,
            language: String,
            country: String,
            seasons: String,
            episodes: String,
            network: String,
            studio: String,
            overview: String,
            genres: Vec<String>,
            tmdb_rating: String,
            tmdb_votes: String,
            tmdb_votes_u64: u64,
            imdb_id: String,
            poster_path: String,
            backdrop_path: String,
        }

        let tmdb_fut = async {
            if !has_tmdb {
                return None;
            }
            if is_tv {
                let d = handles.tmdb_api.get_tv_series_details(tmdb_id).await.ok()?;
                let imdb_id = handles
                    .tmdb_api
                    .get_tv_external_ids(tmdb_id)
                    .await
                    .ok()
                    .and_then(|e| e.imdb_id)
                    .unwrap_or_default();
                let yr = d.first_air_date.get(..4).unwrap_or("").to_string();
                let runtime = d
                    .episode_run_time
                    .first()
                    .copied()
                    .filter(|&m| m > 0)
                    .map(|m| format!("{m}m / ep"))
                    .unwrap_or_default();
                let language = d
                    .spoken_languages
                    .first()
                    .map(|l| {
                        if !l.english_name.is_empty() {
                            l.english_name.clone()
                        } else {
                            l.name.clone()
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| d.original_language.to_uppercase());
                let country = d.origin_country.join(", ");
                let network = d
                    .networks
                    .iter()
                    .filter(|n| !n.name.is_empty())
                    .take(2)
                    .map(|n| n.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(TmdbPart {
                    title: d.name,
                    tagline: d.tagline.trim().to_string(),
                    year: yr,
                    release_date: format_short_date(&d.first_air_date),
                    runtime,
                    status: d.status,
                    language,
                    country,
                    seasons: if d.number_of_seasons > 0 {
                        d.number_of_seasons.to_string()
                    } else {
                        String::new()
                    },
                    episodes: if d.number_of_episodes > 0 {
                        d.number_of_episodes.to_string()
                    } else {
                        String::new()
                    },
                    network,
                    studio: String::new(),
                    overview: d.overview.trim().to_string(),
                    genres: d
                        .genres
                        .into_iter()
                        .map(|g| g.name)
                        .filter(|s| !s.is_empty())
                        .collect(),
                    tmdb_rating: if d.vote_average > 0.05 {
                        format!("{:.1}", d.vote_average)
                    } else {
                        String::new()
                    },
                    tmdb_votes: format_vote_count(d.vote_count),
                    tmdb_votes_u64: d.vote_count.max(0) as u64,
                    imdb_id,
                    poster_path: d.poster_path,
                    backdrop_path: d.backdrop_path,
                })
            } else {
                let d = handles.tmdb_api.get_movie_details(tmdb_id).await.ok()?;
                let yr = d.release_date.get(..4).unwrap_or("").to_string();
                let language = d
                    .spoken_languages
                    .first()
                    .map(|l| {
                        if !l.english_name.is_empty() {
                            l.english_name.clone()
                        } else {
                            l.name.clone()
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
                let country = d
                    .production_countries
                    .iter()
                    .filter(|c| !c.name.is_empty())
                    .take(2)
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let studio = d
                    .production_companies
                    .iter()
                    .filter(|c| !c.name.is_empty())
                    .take(2)
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(TmdbPart {
                    title: d.title,
                    tagline: d.tagline.trim().to_string(),
                    year: yr,
                    release_date: format_short_date(&d.release_date),
                    runtime: format_runtime_mins(d.runtime),
                    status: d.status,
                    language,
                    country,
                    seasons: String::new(),
                    episodes: String::new(),
                    network: String::new(),
                    studio,
                    overview: d.overview.trim().to_string(),
                    genres: d
                        .genres
                        .into_iter()
                        .map(|g| g.name)
                        .filter(|s| !s.is_empty())
                        .collect(),
                    tmdb_rating: if d.vote_average > 0.05 {
                        format!("{:.1}", d.vote_average)
                    } else {
                        String::new()
                    },
                    tmdb_votes: format_vote_count(d.vote_count),
                    tmdb_votes_u64: d.vote_count.max(0) as u64,
                    imdb_id: d.imdb_id,
                    poster_path: d.poster_path,
                    backdrop_path: d.backdrop_path,
                })
            }
        };

        let mdb_fut = async {
            if !has_mdblist {
                return None;
            }
            handles
                .mdblist_api
                .get_media_detail(tmdb_id, is_tv)
                .await
                .ok()
        };

        let (tmdb_res, mdb_res) = tokio::join!(tmdb_fut, mdb_fut);

        if tmdb_res.is_none() && mdb_res.is_none() {
            let _ = weak.upgrade_in_event_loop(move |app| {
                if detail_gen.load(Ordering::SeqCst) == gen {
                    let mut cur = app.get_discover_detail();
                    cur.loading = false;
                    app.set_discover_detail(cur);
                }
            });
            return;
        }

        let tmdb = tmdb_res.unwrap_or_default();
        let mdb = mdb_res.unwrap_or_default();

        let pick = |a: String, b: String, c: String| -> String {
            if !a.is_empty() {
                a
            } else if !b.is_empty() {
                b
            } else {
                c
            }
        };

        let final_title = pick(tmdb.title, mdb.title, title);
        let final_tagline = pick(tmdb.tagline, mdb.tagline, String::new());
        let final_year = pick(
            tmdb.year,
            if mdb.year > 0 {
                mdb.year.to_string()
            } else {
                String::new()
            },
            year,
        );
        let final_release_date = pick(
            tmdb.release_date,
            if !mdb.release_date.is_empty() {
                format_short_date(&mdb.release_date)
            } else {
                String::new()
            },
            String::new(),
        );
        let digital_release = if !mdb.released_digital.is_empty() {
            format_short_date(&mdb.released_digital)
        } else {
            String::new()
        };
        let mdb_runtime = if mdb.runtime > 0 {
            if is_tv {
                format!("{}m / ep", mdb.runtime)
            } else {
                format_runtime_mins(mdb.runtime)
            }
        } else {
            String::new()
        };
        let final_runtime = pick(tmdb.runtime, mdb_runtime, String::new());
        let final_status = pick(tmdb.status, mdb.status, String::new());
        let final_language = pick(tmdb.language, mdb.language, String::new());
        let final_country = pick(tmdb.country, mdb.country, String::new());
        let final_seasons = pick(
            tmdb.seasons,
            if mdb.seasons_count > 0 {
                mdb.seasons_count.to_string()
            } else {
                String::new()
            },
            String::new(),
        );
        let final_episodes = pick(
            tmdb.episodes,
            if mdb.episodes_count > 0 {
                mdb.episodes_count.to_string()
            } else {
                String::new()
            },
            String::new(),
        );
        let final_network = pick(tmdb.network, mdb.network, String::new());
        let final_studio = pick(tmdb.studio, mdb.studio, String::new());
        let final_overview = pick(tmdb.overview, mdb.overview, overview);
        let final_genres = if !tmdb.genres.is_empty() {
            tmdb.genres
        } else if !mdb.genres.is_empty() {
            mdb.genres
        } else {
            genres
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        let final_imdb_id = pick(tmdb.imdb_id, mdb.imdb_id, String::new());
        let poster_path = pick(tmdb.poster_path, mdb.poster_path, cached_poster_path);
        let backdrop_path = pick(tmdb.backdrop_path, mdb.backdrop_path, cached_backdrop_path);

        // Local IMDb cache fallback if MDBList didn't provide IMDb score
        let (cached_imdb_rating, cached_imdb_votes, cached_imdb_votes_u64) =
            if !final_imdb_id.is_empty() {
                handles
                    .imdb_store
                    .get_cache_snapshot()
                    .ok()
                    .and_then(|c| c.ratings.get(&final_imdb_id).cloned())
                    .map(|r| {
                        let score = r
                            .rating
                            .filter(|&v| v > 0.0)
                            .map(|v| format!("{v:.1}"))
                            .unwrap_or_default();
                        let v_u64 = r.votes.unwrap_or(0);
                        let votes = if v_u64 > 0 {
                            compact_votes(v_u64)
                        } else {
                            String::new()
                        };
                        (score, votes, v_u64)
                    })
                    .unwrap_or_default()
            } else {
                (String::new(), String::new(), 0)
            };

        // Build unified multi-source ratings list: start from MDBList's full multi-platform ratings
        // (excluding MDBList score itself since it's already featured in the hero score box, unless it's the only one)
        // and backfill TMDB/IMDb if missing.
        let mut combined_ratings: Vec<MdbListRating> = mdb.ratings;
        if !tmdb.tmdb_rating.is_empty() && !combined_ratings.iter().any(|r| r.source == "tmdb") {
            let sc = tmdb
                .tmdb_rating
                .parse::<f64>()
                .map(|v| (v * 10.0).round() as i32)
                .unwrap_or(0);
            combined_ratings.push(MdbListRating {
                source: "tmdb".into(),
                label: "TMDb".into(),
                short_label: "TMDb".into(),
                value: tmdb.tmdb_rating.clone(),
                scale: "/10".into(),
                score_100: sc,
                votes: tmdb.tmdb_votes_u64,
                url: format!(
                    "https://www.themoviedb.org/{}/{}",
                    if is_tv { "tv" } else { "movie" },
                    tmdb_id
                ),
                tone: 0,
            });
        }
        if !cached_imdb_rating.is_empty() && !combined_ratings.iter().any(|r| r.source == "imdb") {
            let sc = cached_imdb_rating
                .parse::<f64>()
                .map(|v| (v * 10.0).round() as i32)
                .unwrap_or(0);
            combined_ratings.push(MdbListRating {
                source: "imdb".into(),
                label: "IMDb".into(),
                short_label: "IMDb".into(),
                value: cached_imdb_rating.clone(),
                scale: "/10".into(),
                score_100: sc,
                votes: cached_imdb_votes_u64,
                url: format!("https://www.imdb.com/title/{final_imdb_id}/"),
                tone: 2,
            });
        }

        // Fill missing provider URLs on ratings when we have IDs
        for r in &mut combined_ratings {
            if r.url.is_empty() {
                match r.source.as_str() {
                    "imdb" if !final_imdb_id.is_empty() => {
                        r.url = format!("https://www.imdb.com/title/{final_imdb_id}/");
                    }
                    "tmdb" if tmdb_id > 0 => {
                        r.url = format!(
                            "https://www.themoviedb.org/{}/{}",
                            if is_tv { "tv" } else { "movie" },
                            tmdb_id
                        );
                    }
                    "letterboxd" if tmdb_id > 0 && !is_tv => {
                        r.url = format!("https://letterboxd.com/tmdb/{tmdb_id}/");
                    }
                    "trakt" if mdb.trakt_id > 0 => {
                        r.url = format!(
                            "https://trakt.tv/{}/{}",
                            if is_tv { "shows" } else { "movies" },
                            mdb.trakt_id
                        );
                    }
                    "mdblist" if !final_imdb_id.is_empty() => {
                        r.url = format!(
                            "https://mdblist.com/{}/{}",
                            if is_tv { "show" } else { "movie" },
                            final_imdb_id
                        );
                    }
                    _ => {}
                }
            }
        }

        let final_tmdb_rating = if !tmdb.tmdb_rating.is_empty() {
            tmdb.tmdb_rating
        } else {
            combined_ratings
                .iter()
                .find(|r| r.source == "tmdb")
                .map(|r| r.value.clone())
                .unwrap_or_default()
        };
        let final_tmdb_votes = if !tmdb.tmdb_votes.is_empty() {
            tmdb.tmdb_votes
        } else {
            combined_ratings
                .iter()
                .find(|r| r.source == "tmdb" && r.votes > 0)
                .map(|r| compact_votes(r.votes))
                .unwrap_or_default()
        };
        let final_imdb_rating = combined_ratings
            .iter()
            .find(|r| r.source == "imdb")
            .map(|r| r.value.clone())
            .unwrap_or(cached_imdb_rating);
        let final_imdb_votes = combined_ratings
            .iter()
            .find(|r| r.source == "imdb" && r.votes > 0)
            .map(|r| compact_votes(r.votes))
            .unwrap_or(cached_imdb_votes);

        let mdblist_score = if mdb.score > 0 {
            format!("{}%", mdb.score)
        } else {
            String::new()
        };
        let trakt_url = if mdb.trakt_id > 0 {
            format!(
                "https://trakt.tv/{}/{}",
                if is_tv { "shows" } else { "movies" },
                mdb.trakt_id
            )
        } else {
            String::new()
        };
        let mdblist_url = if !final_imdb_id.is_empty() {
            format!(
                "https://mdblist.com/{}/{}",
                if is_tv { "show" } else { "movie" },
                final_imdb_id
            )
        } else {
            String::new()
        };

        let art_weak = weak.clone();
        let art_gen = detail_gen.clone();
        let art_poster = poster_path.clone();
        let art_backdrop = backdrop_path.clone();
        let _ = weak.upgrade_in_event_loop(move |app| {
            if detail_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let cur = app.get_discover_detail();
            if !cur.open || cur.tmdb_id != tmdb_id {
                return;
            }
            let poster = if !poster_path.is_empty() {
                load_cached_poster(&poster_path).unwrap_or(cur.poster)
            } else {
                cur.poster
            };
            let backdrop = if !backdrop_path.is_empty() {
                load_cached_backdrop(&backdrop_path).unwrap_or(cur.backdrop)
            } else {
                cur.backdrop
            };
            let genres_line = final_genres
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let q = torrent_query(&final_title, &final_year);
            app.set_discover_detail(DiscoverDetailItem {
                open: true,
                loading: false,
                tmdb_id,
                is_tv,
                title: final_title.into(),
                tagline: final_tagline.into(),
                year: final_year.into(),
                release_date: final_release_date.into(),
                digital_release: digital_release.into(),
                runtime: final_runtime.into(),
                status: final_status.into(),
                certification: mdb.certification.into(),
                age_rating: mdb.age_rating.into(),
                language: final_language.into(),
                country: final_country.into(),
                seasons: final_seasons.into(),
                episodes: final_episodes.into(),
                network: final_network.into(),
                studio: final_studio.into(),
                last_episode: mdb.last_episode.into(),
                next_episode: mdb.next_episode.into(),
                overview: final_overview.into(),
                genres: strings_model(final_genres),
                genres_line: genres_line.into(),
                streams: strings_model(mdb.streams),
                keywords: strings_model(mdb.keywords),
                ratings: ratings_to_model(&combined_ratings),
                mdblist_score: mdblist_score.into(),
                tmdb_rating: final_tmdb_rating.into(),
                tmdb_votes: final_tmdb_votes.into(),
                imdb_rating: final_imdb_rating.into(),
                imdb_votes: final_imdb_votes.into(),
                imdb_id: final_imdb_id.into(),
                trailer_url: mdb.trailer_url.into(),
                awards: mdb.awards.into(),
                budget: mdb.budget.into(),
                revenue: mdb.revenue.into(),
                trakt_url: trakt_url.into(),
                mdblist_url: mdblist_url.into(),
                in_watchlist: cur.in_watchlist,
                in_library: cur.in_library,
                query: q.into(),
                tint: cur.tint,
                poster,
                backdrop,
            });
        });

        if !art_poster.is_empty() && load_cached_poster(&art_poster).is_none() {
            download_posters(vec![art_poster.clone()]).await;
        }
        if !art_backdrop.is_empty() {
            download_backdrop_hd(art_backdrop.clone()).await;
        }
        let _ = art_weak.upgrade_in_event_loop(move |app| {
            if art_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let mut cur = app.get_discover_detail();
            if !cur.open || cur.tmdb_id != tmdb_id {
                return;
            }
            if let Some(img) = load_cached_poster(&art_poster) {
                cur.poster = img;
            }
            if let Some(img) = load_cached_backdrop(&art_backdrop) {
                cur.backdrop = img;
            }
            app.set_discover_detail(cur);
        });
    });
}

pub(super) fn install(app: &AppWindow, services: &Services, state: &UiState) {
    let cached = Arc::new(Mutex::new(CachedDiscover::default()));
    let generation = Arc::new(AtomicU64::new(0));
    let detail_generation = Arc::new(AtomicU64::new(0));
    let handles = DiscoverHandles {
        tmdb_api: services.tmdb_api.clone(),
        mdblist_api: services.mdblist_api.clone(),
        tree: state.tree.clone(),
        matched_store: services.matched_store.clone(),
        tmdb_store: services.tmdb_store.clone(),
        imdb_store: services.imdb_store.clone(),
        watchlist_sync: services.watchlist_sync.clone(),
        config: services.config.clone(),
        rt: services.rt.clone(),
    };

    if let Some(provider) = handles.config.discover_provider() {
        show_provider(app, provider);
    }
    app.on_discover_provider_chosen({
        let config = handles.config.clone();
        move |provider| {
            if let Err(err) = config.set_discover_provider(provider) {
                tracing::warn!("could not save the Discover provider: {err:#}");
            }
        }
    });

    app.on_discover_refresh({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move |force| {
            if !handles.config.show_discover() {
                // Drop results a settings change made stale; reload when shown again.
                if force {
                    generation.fetch_add(1, Ordering::SeqCst);
                    *cached.lock().unwrap() = CachedDiscover::default();
                }
                return;
            }
            if let Some(app) = weak.upgrade() {
                let remote_search =
                    app.get_discover_search_active() && !app.get_discover_query().trim().is_empty();
                run_browse_fetch(
                    &app,
                    force,
                    false,
                    remote_search,
                    cached.clone(),
                    generation.clone(),
                    handles.clone(),
                );
            }
        }
    });

    app.on_discover_browse_changed({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                let remote_search =
                    app.get_discover_search_active() && !app.get_discover_query().trim().is_empty();
                run_browse_fetch(
                    &app,
                    true,
                    false,
                    remote_search,
                    cached.clone(),
                    generation.clone(),
                    handles.clone(),
                );
            }
        }
    });

    app.on_discover_load_more({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                let remote_search = cached.lock().unwrap().remote_search_active;
                run_browse_fetch(
                    &app,
                    false,
                    true,
                    remote_search,
                    cached.clone(),
                    generation.clone(),
                    handles.clone(),
                );
            }
        }
    });

    app.on_discover_search_submitted({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                let has_query = !app.get_discover_query().trim().is_empty();
                run_browse_fetch(
                    &app,
                    true,
                    false,
                    has_query,
                    cached.clone(),
                    generation.clone(),
                    handles.clone(),
                );
            }
        }
    });

    app.on_discover_query_changed({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let query_empty = app.get_discover_query().trim().is_empty();
            if query_empty && (app.get_discover_search_active() || app.get_discover_loading()) {
                run_browse_fetch(
                    &app,
                    true,
                    false,
                    false,
                    cached.clone(),
                    generation.clone(),
                    handles.clone(),
                );
                return;
            }
            let mut guard = cached.lock().unwrap();
            if guard.loaded_key.is_some() {
                let _ = apply_discover_models(&app, &mut guard, &handles, true);
            }
        }
    });

    app.on_discover_open_detail({
        let weak = app.as_weak();
        let detail_gen = detail_generation.clone();
        let cached = cached.clone();
        let handles = handles;
        move |tmdb_id, is_tv, title, year, rating, genres, overview| {
            if let Some(app) = weak.upgrade() {
                open_detail_modal(
                    &app,
                    tmdb_id,
                    is_tv,
                    title.to_string(),
                    year.to_string(),
                    rating.to_string(),
                    genres.to_string(),
                    overview.to_string(),
                    detail_gen.clone(),
                    cached.clone(),
                    handles.clone(),
                );
            }
        }
    });

    app.on_discover_close_detail({
        let weak = app.as_weak();
        let detail_gen = detail_generation;
        move || {
            detail_gen.fetch_add(1, Ordering::SeqCst);
            if let Some(app) = weak.upgrade() {
                let mut cur = app.get_discover_detail();
                cur.open = false;
                cur.loading = false;
                app.set_discover_detail(cur);
            }
        }
    });

    app.on_discover_open_external(|kind, tmdb_id, is_tv, imdb_id| {
        let url = match kind.as_str() {
            "imdb" if !imdb_id.is_empty() => format!("https://www.imdb.com/title/{imdb_id}/"),
            "tmdb" if tmdb_id > 0 => format!(
                "https://www.themoviedb.org/{}/{}",
                if is_tv { "tv" } else { "movie" },
                tmdb_id
            ),
            "letterboxd" if tmdb_id > 0 && !is_tv => {
                format!("https://letterboxd.com/tmdb/{tmdb_id}/")
            }
            _ => return,
        };
        let _ = open::that(url);
    });

    app.on_discover_open_url(|url| {
        let u = url.trim();
        if u.starts_with("https://") || u.starts_with("http://") {
            let _ = open::that(u);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::tmdb::Episode;
    use crate::storage::tmdb_store::CacheEntry;
    use std::collections::HashMap;

    #[test]
    fn torrent_search_uses_the_title_and_year() {
        assert_eq!(torrent_query("Dune", "2021"), "Dune 2021");
        assert_eq!(torrent_query("Severance", "2022"), "Severance 2022");
        assert_eq!(torrent_query("Untitled", ""), "Untitled");
    }

    #[test]
    fn unchosen_provider_follows_the_configured_keys() {
        assert_eq!(default_provider(false, true), PROVIDER_TMDB);
        assert_eq!(default_provider(true, true), PROVIDER_MDBLIST);
        assert_eq!(default_provider(false, false), PROVIDER_MDBLIST);
        assert_eq!(sort_for_provider("mdb-score", PROVIDER_TMDB), "rate-high");
        assert_eq!(
            sort_for_provider("rate-high", PROVIDER_MDBLIST),
            "mdb-score"
        );
        assert_eq!(sort_for_provider("date-new", PROVIDER_TMDB), "date-new");
    }

    #[test]
    fn library_ids_require_live_file_and_metadata() {
        let existing: HashSet<String> = ["100", "200", "300"]
            .into_iter()
            .map(String::from)
            .collect();

        let mut matched = MatchedData::default();
        matched.movies.insert("100".into(), 10);
        matched.movies.insert("999".into(), 11);
        matched.movies.insert("200".into(), 12);
        matched.tv.insert("300".into(), 5001);
        matched.tv.insert("888".into(), 6001);

        let mut cache = TMDBCache::default();
        for (id, title) in [(10, "Live Movie"), (11, "Deleted Movie")] {
            let mut sub = HashMap::new();
            sub.insert(
                "details_en-US".into(),
                CacheEntry {
                    data: serde_json::to_value(MovieDetails {
                        id,
                        title: title.into(),
                        ..Default::default()
                    })
                    .unwrap(),
                },
            );
            cache.movies.insert(id.to_string(), sub);
        }

        let mut live_show = HashMap::new();
        live_show.insert(
            "details_en-US".into(),
            CacheEntry {
                data: serde_json::to_value(TVSeriesDetails {
                    id: 50,
                    name: "Live Show".into(),
                    ..Default::default()
                })
                .unwrap(),
            },
        );
        live_show.insert(
            "season_1_en-US".into(),
            CacheEntry {
                data: serde_json::to_value(TVSeasonDetails {
                    season_number: 1,
                    episodes: vec![Episode {
                        id: 5001,
                        episode_number: 1,
                        season_number: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .unwrap(),
            },
        );
        cache.tv.insert("50".into(), live_show);

        let mut deleted_show = HashMap::new();
        deleted_show.insert(
            "details_en-US".into(),
            CacheEntry {
                data: serde_json::to_value(TVSeriesDetails {
                    id: 60,
                    name: "Deleted Show".into(),
                    ..Default::default()
                })
                .unwrap(),
            },
        );
        deleted_show.insert(
            "season_1_en-US".into(),
            CacheEntry {
                data: serde_json::to_value(TVSeasonDetails {
                    season_number: 1,
                    episodes: vec![Episode {
                        id: 6001,
                        episode_number: 1,
                        season_number: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .unwrap(),
            },
        );
        cache.tv.insert("60".into(), deleted_show);

        let (movies, tv) = library_tmdb_ids_from_snapshots(&existing, &matched, &cache);
        assert!(movies.contains(&10));
        assert!(!movies.contains(&11));
        assert!(!movies.contains(&12));
        assert!(tv.contains(&50));
        assert!(!tv.contains(&60));
    }
}
