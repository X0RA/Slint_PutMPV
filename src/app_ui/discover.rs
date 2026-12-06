//! Discover ("What's New") bridge: queries TMDB `/discover/movie`, `/trending/movie/week`,
//! and `/search/movie` with decade, year, genre, sort, and pagination support, caches
//! poster artwork, and binds `DiscoverItem` models to `AppWindow`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::{Color, ComponentHandle, ModelRc, VecModel};

use crate::metadata::tmdb::{DiscoverBrowseQuery, DiscoverChartEntry, TMDBAPI};
use crate::putio::watchlist::MediaKind;
use crate::storage::matched_store::MatchedStore;
use crate::storage::tmdb_store::TMDBStore;
use crate::sync::watchlist_sync::WatchlistSyncService;
use crate::{AppWindow, DiscoverItem};

use super::media::{download_posters, load_cached_poster};
use super::Services;

#[derive(Clone)]
struct DiscoverHandles {
    tmdb_api: Arc<TMDBAPI>,
    matched_store: Arc<MatchedStore>,
    tmdb_store: Arc<TMDBStore>,
    watchlist_sync: Arc<WatchlistSyncService>,
    rt: Arc<tokio::runtime::Runtime>,
}

#[derive(Clone, Default)]
struct CachedDiscover {
    entries: Vec<DiscoverChartEntry>,
    loaded_key: Option<DiscoverBrowseQuery>,
    page: i32,
    total_pages: i32,
    total_results: i32,
    remote_search_active: bool,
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
    if count >= 1_000_000 {
        format!("{:.1}M", f64::from(count) / 1_000_000.0)
    } else if count >= 10_000 {
        format!("{}K", count / 1_000)
    } else if count >= 1_000 {
        format!("{:.1}K", f64::from(count) / 1_000.0)
    } else if count > 0 {
        count.to_string()
    } else {
        String::new()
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

fn library_tmdb_ids(handles: &DiscoverHandles) -> (HashSet<i32>, HashSet<i32>) {
    let mut movies = HashSet::new();
    let mut tv = HashSet::new();
    if let Ok(matched) = handles.matched_store.get_matched_snapshot() {
        for &movie_id in matched.movies.values() {
            movies.insert(movie_id);
        }
        if !matched.tv.is_empty() {
            if let Ok(cache) = handles.tmdb_store.get_cache_snapshot() {
                for series_key in cache.tv.keys() {
                    if let Ok(series_id) = series_key.parse::<i32>() {
                        tv.insert(series_id);
                    }
                }
            }
        }
    }
    (movies, tv)
}

fn watchlist_key_set(handles: &DiscoverHandles) -> HashSet<(i32, bool)> {
    handles
        .watchlist_sync
        .visible_entries()
        .into_iter()
        .map(|e| (e.tmdb_id, e.kind == MediaKind::Tv))
        .collect()
}

fn current_browse_query(app: &AppWindow, include_search: bool, page: i32) -> DiscoverBrowseQuery {
    DiscoverBrowseQuery {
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
    }
}

fn build_item(
    entry: &DiscoverChartEntry,
    upcoming_mode: bool,
    now_year: i32,
    watchlist_keys: &HashSet<(i32, bool)>,
    library_movies: &HashSet<i32>,
    library_tv: &HashSet<i32>,
    missing_posters: &mut Vec<String>,
) -> DiscoverItem {
    let is_tv = entry.is_tv();
    let title = entry.display_title().trim();
    let year = entry.release_year();
    let year_num = year.parse::<i32>().unwrap_or(0);
    let rating = if entry.vote_average > 0.05 {
        format!("{:.1}", entry.vote_average)
    } else {
        String::new()
    };
    let genres = tmdb_genre_names(&entry.genre_ids);
    let in_library = if is_tv {
        library_tv.contains(&entry.id)
    } else {
        library_movies.contains(&entry.id)
    };

    let badge = if upcoming_mode || year_num > now_year {
        "Upcoming".to_string()
    } else if in_library {
        "In library".to_string()
    } else if year_num == now_year {
        "New".to_string()
    } else if !rating.is_empty() {
        format!("★ {rating}")
    } else {
        String::new()
    };

    let mut meta_parts: Vec<String> = Vec::new();
    if !year.is_empty() {
        meta_parts.push(year.to_string());
    }
    if !genres.is_empty() {
        meta_parts.push(genres.clone());
    }
    if !rating.is_empty() && !badge.starts_with('★') {
        meta_parts.push(format!("★ {rating}"));
    }
    let subtitle = meta_parts.join(" · ");

    let query = if year.is_empty() || is_tv {
        title.to_string()
    } else {
        format!("{title} {year}")
    };
    let (tint, ink) = tint_for_id(entry.id);

    let poster = if entry.poster_path.is_empty() {
        Default::default()
    } else if let Some(img) = load_cached_poster(&entry.poster_path) {
        img
    } else {
        missing_posters.push(entry.poster_path.clone());
        Default::default()
    };

    DiscoverItem {
        tmdb_id: entry.id,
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
        in_watchlist: watchlist_keys.contains(&(entry.id, is_tv)),
        in_library,
        poster,
        backdrop: Default::default(),
        genres: genres.into(),
        vote_count: format_vote_count(entry.vote_count).into(),
    }
}

fn apply_discover_models(
    app: &AppWindow,
    cached: &CachedDiscover,
    handles: &DiscoverHandles,
) -> Vec<String> {
    let watchlist_keys = watchlist_key_set(handles);
    let (library_movies, library_tv) = library_tmdb_ids(handles);
    let upcoming_mode = app.get_discover_decade() < 0;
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
                upcoming_mode,
                now_year,
                &watchlist_keys,
                &library_movies,
                &library_tv,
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
    app.set_discover_has_more(
        cached.page > 0 && cached.page < cached.total_pages && local_filter.is_empty(),
    );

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
            let guard = cached.lock().unwrap();
            if guard.loaded_key.is_some() {
                let _ = apply_discover_models(&app, &guard, &handles);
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
    let has_key = handles.tmdb_api.active_key_source_label().is_some();
    app.set_discover_has_tmdb_key(has_key);

    if !has_key {
        {
            let mut guard = cached.lock().unwrap();
            *guard = CachedDiscover::default();
        }
        app.set_discover_loading(false);
        app.set_discover_loading_more(false);
        app.set_discover_error("".into());
        app.set_discover_whats_new_items(ModelRc::new(VecModel::from(
            Vec::<DiscoverItem>::new(),
        )));
        app.set_discover_total_results(0);
        app.set_discover_has_more(false);
        return;
    }

    let next_page = if append {
        let guard = cached.lock().unwrap();
        if guard.page <= 0 || guard.page >= guard.total_pages {
            return;
        }
        guard.page + 1
    } else {
        1
    };

    let query = current_browse_query(app, include_search, next_page);
    let key = DiscoverBrowseQuery {
        page: 1,
        ..query.clone()
    };

    if !force && !append {
        let guard = cached.lock().unwrap();
        if guard.loaded_key.as_ref() == Some(&key) {
            let missing = apply_discover_models(app, &guard, &handles);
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
        let res = handles.tmdb_api.discover_browse(&query).await;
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
                            let mut seen: HashSet<(i32, bool)> = guard
                                .entries
                                .iter()
                                .map(|e| (e.id, e.is_tv()))
                                .collect();
                            for entry in page_res.results {
                                if seen.insert((entry.id, entry.is_tv())) {
                                    guard.entries.push(entry);
                                }
                            }
                        } else {
                            guard.entries = page_res.results;
                            guard.loaded_key = Some(key);
                        }
                        guard.page = page_res.page;
                        guard.total_pages = page_res.total_pages;
                        guard.total_results = page_res.total_results;
                        guard.remote_search_active = remote_search;
                        apply_discover_models(&app, &guard, &handles)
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
                    app.set_discover_error(format!("Could not load Discover titles: {err}").into());
                }
            }
        });
    });
}

pub(super) fn install(app: &AppWindow, services: &Services) {
    let cached = Arc::new(Mutex::new(CachedDiscover::default()));
    let generation = Arc::new(AtomicU64::new(0));
    let handles = DiscoverHandles {
        tmdb_api: services.tmdb_api.clone(),
        matched_store: services.matched_store.clone(),
        tmdb_store: services.tmdb_store.clone(),
        watchlist_sync: services.watchlist_sync.clone(),
        rt: services.rt.clone(),
    };

    app.on_discover_refresh({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move |force| {
            if let Some(app) = weak.upgrade() {
                let remote_search = cached.lock().unwrap().remote_search_active
                    && !app.get_discover_query().trim().is_empty();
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
                run_browse_fetch(
                    &app,
                    true,
                    false,
                    false,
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
        let handles = handles;
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let query_empty = app.get_discover_query().trim().is_empty();
            let was_remote = cached.lock().unwrap().remote_search_active;
            if query_empty && was_remote {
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
            let guard = cached.lock().unwrap();
            if guard.loaded_key.is_some() {
                let _ = apply_discover_models(&app, &guard, &handles);
            }
        }
    });
}
