//! Discover ("What's New") bridge: queries TMDB `/discover/{movie|tv}`,
//! `/trending/{movie|tv}/week`, and `/search/{movie|tv}` with media type, decade,
//! year, genre, sort, and pagination support, caches poster/backdrop artwork,
//! and powers the Discover Details modal with live TMDB + IMDb info.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel};

use crate::metadata::tmdb::{
    DiscoverBrowseQuery, DiscoverChartEntry, MovieDetails, TVSeasonDetails, TVSeriesDetails,
    TMDBAPI,
};
use crate::putio::types::{DirectoryNode, UnifiedDirectoryTree};
use crate::putio::watchlist::MediaKind;
use crate::storage::imdb_store::ImdbStore;
use crate::storage::matched_store::{MatchedData, MatchedStore};
use crate::storage::tmdb_store::{TMDBCache, TMDBStore};
use crate::sync::watchlist_sync::WatchlistSyncService;
use crate::{AppWindow, DiscoverDetailItem, DiscoverItem};

use super::media::{
    download_backdrop_hd, download_posters, load_cached_backdrop, load_cached_poster,
};
use super::ratings::compact_votes;
use super::{Services, UiState};

#[derive(Clone)]
struct DiscoverHandles {
    tmdb_api: Arc<TMDBAPI>,
    tree: Arc<RwLock<UnifiedDirectoryTree>>,
    matched_store: Arc<MatchedStore>,
    tmdb_store: Arc<TMDBStore>,
    imdb_store: Arc<ImdbStore>,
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
    let mut parts = raw.split('-');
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

fn current_browse_query(app: &AppWindow, include_search: bool, page: i32) -> DiscoverBrowseQuery {
    DiscoverBrowseQuery {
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
    if !genres.is_empty() {
        meta_parts.push(genres.clone());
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

fn genres_model(names: Vec<String>) -> ModelRc<SharedString> {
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
    let (library_movies, library_tv) = library_tmdb_ids(&handles);
    let in_watchlist = watchlist_keys.contains(&(tmdb_id, is_tv));
    let in_library = if is_tv {
        library_tv.contains(&tmdb_id)
    } else {
        library_movies.contains(&tmdb_id)
    };
    let (tint, _) = tint_for_id(tmdb_id);

    // Grab cached paths immediately if present in current browse cache.
    let (cached_poster_path, cached_backdrop_path, cached_votes) = {
        let guard = cached.lock().unwrap();
        guard
            .entries
            .iter()
            .find(|e| e.id == tmdb_id && e.is_tv() == is_tv)
            .map(|e| (e.poster_path.clone(), e.backdrop_path.clone(), e.vote_count))
            .unwrap_or_default()
    };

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
    let query = if year.is_empty() || is_tv {
        title.clone()
    } else {
        format!("{title} {year}")
    };

    app.set_discover_detail(DiscoverDetailItem {
        open: true,
        loading: tmdb_id > 0 && handles.tmdb_api.active_key_source_label().is_some(),
        tmdb_id,
        is_tv,
        title: title.clone().into(),
        tagline: "".into(),
        year: year.clone().into(),
        release_date: "".into(),
        runtime: "".into(),
        status: "".into(),
        language: "".into(),
        country: "".into(),
        seasons: "".into(),
        episodes: "".into(),
        network: "".into(),
        studio: "".into(),
        overview: overview.clone().into(),
        genres: genres_model(initial_genres),
        genres_line: genres.clone().into(),
        tmdb_rating: rating.clone().into(),
        tmdb_votes: format_vote_count(cached_votes).into(),
        imdb_rating: "".into(),
        imdb_votes: "".into(),
        imdb_id: "".into(),
        in_watchlist,
        in_library,
        query: query.clone().into(),
        tint,
        poster,
        backdrop,
    });

    if tmdb_id <= 0 || handles.tmdb_api.active_key_source_label().is_none() {
        return;
    }

    let weak = app.as_weak();
    let rt = handles.rt.clone();
    rt.spawn(async move {
        struct LoadedDetail {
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
            imdb_id: String,
            poster_path: String,
            backdrop_path: String,
        }

        let loaded = if is_tv {
            let Ok(d) = handles.tmdb_api.get_tv_series_details(tmdb_id).await else {
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if detail_gen.load(Ordering::SeqCst) == gen {
                        let mut cur = app.get_discover_detail();
                        cur.loading = false;
                        app.set_discover_detail(cur);
                    }
                });
                return;
            };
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
            LoadedDetail {
                title: if d.name.is_empty() { title } else { d.name },
                tagline: d.tagline.trim().to_string(),
                year: if yr.is_empty() { year } else { yr },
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
                overview: if d.overview.trim().is_empty() {
                    overview
                } else {
                    d.overview.trim().to_string()
                },
                genres: d
                    .genres
                    .into_iter()
                    .map(|g| g.name)
                    .filter(|s| !s.is_empty())
                    .collect(),
                tmdb_rating: if d.vote_average > 0.05 {
                    format!("{:.1}", d.vote_average)
                } else {
                    rating
                },
                tmdb_votes: format_vote_count(d.vote_count),
                imdb_id,
                poster_path: d.poster_path,
                backdrop_path: d.backdrop_path,
            }
        } else {
            let Ok(d) = handles.tmdb_api.get_movie_details(tmdb_id).await else {
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if detail_gen.load(Ordering::SeqCst) == gen {
                        let mut cur = app.get_discover_detail();
                        cur.loading = false;
                        app.set_discover_detail(cur);
                    }
                });
                return;
            };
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
            LoadedDetail {
                title: if d.title.is_empty() { title } else { d.title },
                tagline: d.tagline.trim().to_string(),
                year: if yr.is_empty() { year } else { yr },
                release_date: format_short_date(&d.release_date),
                runtime: format_runtime_mins(d.runtime),
                status: d.status,
                language,
                country,
                seasons: String::new(),
                episodes: String::new(),
                network: String::new(),
                studio,
                overview: if d.overview.trim().is_empty() {
                    overview
                } else {
                    d.overview.trim().to_string()
                },
                genres: d
                    .genres
                    .into_iter()
                    .map(|g| g.name)
                    .filter(|s| !s.is_empty())
                    .collect(),
                tmdb_rating: if d.vote_average > 0.05 {
                    format!("{:.1}", d.vote_average)
                } else {
                    rating
                },
                tmdb_votes: format_vote_count(d.vote_count),
                imdb_id: d.imdb_id,
                poster_path: d.poster_path,
                backdrop_path: d.backdrop_path,
            }
        };

        if !loaded.poster_path.is_empty() && load_cached_poster(&loaded.poster_path).is_none() {
            download_posters(vec![loaded.poster_path.clone()]).await;
        }
        if !loaded.backdrop_path.is_empty() {
            download_backdrop_hd(loaded.backdrop_path.clone()).await;
        }

        let (imdb_rating, imdb_votes) = if !loaded.imdb_id.is_empty() {
            handles
                .imdb_store
                .get_cache_snapshot()
                .ok()
                .and_then(|c| c.ratings.get(&loaded.imdb_id).cloned())
                .map(|r| {
                    let score = r
                        .rating
                        .filter(|&v| v > 0.0)
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_default();
                    let votes = r
                        .votes
                        .filter(|&v| v > 0)
                        .map(compact_votes)
                        .unwrap_or_default();
                    (score, votes)
                })
                .unwrap_or_default()
        } else {
            (String::new(), String::new())
        };

        let _ = weak.upgrade_in_event_loop(move |app| {
            if detail_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let cur = app.get_discover_detail();
            if !cur.open {
                return;
            }
            let poster = if !loaded.poster_path.is_empty() {
                load_cached_poster(&loaded.poster_path).unwrap_or(cur.poster)
            } else {
                cur.poster
            };
            let backdrop = if !loaded.backdrop_path.is_empty() {
                load_cached_backdrop(&loaded.backdrop_path).unwrap_or(cur.backdrop)
            } else {
                cur.backdrop
            };
            let genres_line = loaded.genres.join(", ");
            let q = if loaded.year.is_empty() || is_tv {
                loaded.title.clone()
            } else {
                format!("{} {}", loaded.title, loaded.year)
            };
            let watchlist_keys = watchlist_key_set(&handles);
            app.set_discover_detail(DiscoverDetailItem {
                open: true,
                loading: false,
                tmdb_id,
                is_tv,
                title: loaded.title.into(),
                tagline: loaded.tagline.into(),
                year: loaded.year.into(),
                release_date: loaded.release_date.into(),
                runtime: loaded.runtime.into(),
                status: loaded.status.into(),
                language: loaded.language.into(),
                country: loaded.country.into(),
                seasons: loaded.seasons.into(),
                episodes: loaded.episodes.into(),
                network: loaded.network.into(),
                studio: loaded.studio.into(),
                overview: loaded.overview.into(),
                genres: genres_model(loaded.genres),
                genres_line: genres_line.into(),
                tmdb_rating: loaded.tmdb_rating.into(),
                tmdb_votes: loaded.tmdb_votes.into(),
                imdb_rating: imdb_rating.into(),
                imdb_votes: imdb_votes.into(),
                imdb_id: loaded.imdb_id.into(),
                in_watchlist: watchlist_keys.contains(&(tmdb_id, is_tv)),
                in_library: cur.in_library,
                query: q.into(),
                tint: cur.tint,
                poster,
                backdrop,
            });
        });
    });
}

pub(super) fn install(app: &AppWindow, services: &Services, state: &UiState) {
    let cached = Arc::new(Mutex::new(CachedDiscover::default()));
    let generation = Arc::new(AtomicU64::new(0));
    let detail_generation = Arc::new(AtomicU64::new(0));
    let handles = DiscoverHandles {
        tmdb_api: services.tmdb_api.clone(),
        tree: state.tree.clone(),
        matched_store: services.matched_store.clone(),
        tmdb_store: services.tmdb_store.clone(),
        imdb_store: services.imdb_store.clone(),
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
        let handles = handles.clone();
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::tmdb::Episode;
    use crate::storage::tmdb_store::CacheEntry;
    use std::collections::HashMap;

    #[test]
    fn library_ids_require_live_file_and_metadata() {
        let existing: HashSet<String> = ["100", "200", "300"]
            .into_iter()
            .map(String::from)
            .collect();

        let mut matched = MatchedData::default();
        // Live movie with metadata -> included
        matched.movies.insert("100".into(), 10);
        // Deleted movie with stale match + metadata -> excluded
        matched.movies.insert("999".into(), 11);
        // Live movie with no metadata in TMDB cache -> excluded
        matched.movies.insert("200".into(), 12);
        // Live TV episode matched to TMDB with metadata -> included
        matched.tv.insert("300".into(), 5001);
        // Deleted TV episode with stale match + metadata -> excluded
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

        // TV show 50 has live matched episode 5001 -> included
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

        // TV show 60 only has deleted episode 6001 -> excluded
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
