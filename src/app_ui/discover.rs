//! Discover ("What's New") bridge: fetches live TMDB charts (airing TV, streaming,
//! in-theaters, trending this week, and upcoming movies), caches poster & backdrop art,
//! maps genre IDs and release dates, and binds `DiscoverItem` models to `AppWindow`.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::{Color, ComponentHandle, ModelRc, VecModel};

use crate::metadata::tmdb::{DiscoverChartEntry, DiscoverCharts, TMDBAPI};
use crate::putio::watchlist::MediaKind;
use crate::storage::matched_store::MatchedStore;
use crate::storage::tmdb_store::TMDBStore;
use crate::sync::watchlist_sync::WatchlistSyncService;
use crate::{AppWindow, DiscoverItem};

use super::media::{
    download_backdrop_hd, download_posters, load_cached_backdrop, load_cached_poster,
};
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
    charts: DiscoverCharts,
    loaded: bool,
    active_filter: String,
}

struct MissingArtwork {
    posters: Vec<String>,
    hd_backdrops: Vec<String>,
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
                if out.len() >= 3 {
                    break;
                }
            }
        }
    }
    out.join(", ")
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

#[allow(clippy::too_many_arguments)]
fn build_item(
    entry: &DiscoverChartEntry,
    badge: &str,
    channel: &str,
    bucket: &str,
    want_hd_backdrop: bool,
    watchlist_keys: &HashSet<(i32, bool)>,
    library_movies: &HashSet<i32>,
    library_tv: &HashSet<i32>,
    missing: &mut MissingArtwork,
) -> DiscoverItem {
    let is_tv = entry.is_tv();
    let title = entry.display_title().trim();
    let year = entry.release_year();
    let rating = if entry.vote_average > 0.05 {
        format!("{:.1}", entry.vote_average)
    } else {
        String::new()
    };
    let formatted_date = if !entry.raw_date().is_empty() {
        format_short_date(entry.raw_date())
    } else {
        year.to_string()
    };
    let subtitle = if bucket == "upcoming" && !formatted_date.is_empty() {
        formatted_date
    } else if !formatted_date.is_empty() {
        format!("{} · {formatted_date}", if is_tv { "TV" } else { "Movie" })
    } else {
        if is_tv { "TV Show" } else { "Movie" }.to_string()
    };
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
        missing.posters.push(entry.poster_path.clone());
        Default::default()
    };

    let backdrop = if !entry.backdrop_path.is_empty() {
        if want_hd_backdrop {
            missing.hd_backdrops.push(entry.backdrop_path.clone());
        }
        if let Some(img) = load_cached_backdrop(&entry.backdrop_path) {
            img
        } else {
            missing.posters.push(entry.backdrop_path.clone());
            poster.clone()
        }
    } else {
        poster.clone()
    };

    let in_library = if is_tv {
        library_tv.contains(&entry.id)
    } else {
        library_movies.contains(&entry.id)
    };

    DiscoverItem {
        tmdb_id: entry.id,
        title: title.into(),
        is_tv,
        year: year.into(),
        rating: rating.into(),
        badge: badge.into(),
        channel: channel.into(),
        subtitle: subtitle.into(),
        overview: entry.overview.trim().into(),
        bucket: bucket.into(),
        query: query.into(),
        tint,
        ink,
        in_watchlist: watchlist_keys.contains(&(entry.id, is_tv)),
        in_library,
        poster,
        backdrop,
        genres: tmdb_genre_names(&entry.genre_ids).into(),
        vote_count: format_vote_count(entry.vote_count).into(),
    }
}

fn build_interleaved_whats_new<'a>(
    charts: &'a DiscoverCharts,
    filter: &str,
) -> Vec<(&'a DiscoverChartEntry, &'static str, &'static str, &'static str)> {
    let mut out = Vec::new();
    let mut seen: HashSet<(i32, bool)> = HashSet::new();
    let mut push_unique =
        |entry: &'a DiscoverChartEntry,
         badge: &'static str,
         channel: &'static str,
         bucket: &'static str| {
            if out.len() >= 12 || entry.id == 0 || entry.display_title().trim().is_empty() {
                return;
            }
            if seen.insert((entry.id, entry.is_tv())) {
                out.push((entry, badge, channel, bucket));
            }
        };

    match filter {
        "airing" => {
            for e in charts.airing_tv.iter().take(12) {
                push_unique(e, "AIRING NOW", "On the air", "airing");
            }
        }
        "streaming" => {
            for e in charts.streaming_movies.iter().take(12) {
                push_unique(e, "STREAMING", "Digital release", "streaming");
            }
        }
        "theaters" => {
            for e in charts.in_theaters.iter().take(12) {
                push_unique(e, "IN THEATERS", "Now playing", "theaters");
            }
        }
        _ => {
            let max_len = charts
                .airing_tv
                .len()
                .max(charts.streaming_movies.len())
                .max(charts.in_theaters.len())
                .min(6);
            for i in 0..max_len {
                if let Some(e) = charts.airing_tv.get(i) {
                    push_unique(e, "AIRING NOW", "On the air", "airing");
                }
                if let Some(e) = charts.streaming_movies.get(i) {
                    push_unique(e, "STREAMING", "Digital release", "streaming");
                }
                if let Some(e) = charts.in_theaters.get(i) {
                    push_unique(e, "IN THEATERS", "Now playing", "theaters");
                }
            }
        }
    }
    out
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

fn apply_discover_models(
    app: &AppWindow,
    cached: &CachedDiscover,
    handles: &DiscoverHandles,
) -> MissingArtwork {
    let watchlist_keys = watchlist_key_set(handles);
    let (library_movies, library_tv) = library_tmdb_ids(handles);
    let mut missing = MissingArtwork {
        posters: Vec::new(),
        hd_backdrops: Vec::new(),
    };

    let filter = if cached.active_filter.is_empty() {
        "all"
    } else {
        cached.active_filter.as_str()
    };

    let query = app.get_discover_query().trim().to_ascii_lowercase();
    let matches_query = |item: &DiscoverItem| -> bool {
        if query.is_empty() {
            return true;
        }
        item.title.to_ascii_lowercase().contains(&query)
            || item.genres.to_ascii_lowercase().contains(&query)
            || item.year.to_ascii_lowercase().contains(&query)
            || item.overview.to_ascii_lowercase().contains(&query)
    };

    let whats_new: Vec<DiscoverItem> = build_interleaved_whats_new(&cached.charts, filter)
        .into_iter()
        .enumerate()
        .map(|(idx, (entry, badge, channel, bucket))| {
            build_item(
                entry,
                badge,
                channel,
                bucket,
                idx < 3,
                &watchlist_keys,
                &library_movies,
                &library_tv,
                &mut missing,
            )
        })
        .filter(|item| matches_query(item))
        .collect();

    let mut seen_trending = HashSet::new();
    let trending: Vec<DiscoverItem> = cached
        .charts
        .trending_week
        .iter()
        .filter(|e| {
            e.id != 0
                && !e.display_title().trim().is_empty()
                && seen_trending.insert((e.id, e.is_tv()))
        })
        .take(10)
        .map(|entry| {
            build_item(
                entry,
                "TRENDING",
                if entry.is_tv() {
                    "Trending TV"
                } else {
                    "Trending Movie"
                },
                "trending",
                false,
                &watchlist_keys,
                &library_movies,
                &library_tv,
                &mut missing,
            )
        })
        .filter(|item| matches_query(item))
        .collect();

    let mut seen_upcoming = HashSet::new();
    let coming_soon: Vec<DiscoverItem> = cached
        .charts
        .coming_soon
        .iter()
        .filter(|e| {
            e.id != 0
                && !e.display_title().trim().is_empty()
                && seen_upcoming.insert((e.id, e.is_tv()))
        })
        .take(10)
        .map(|entry| {
            build_item(
                entry,
                "UPCOMING",
                "Coming soon",
                "upcoming",
                false,
                &watchlist_keys,
                &library_movies,
                &library_tv,
                &mut missing,
            )
        })
        .filter(|item| matches_query(item))
        .collect();

    app.set_discover_whats_new_items(ModelRc::new(VecModel::from(whats_new)));
    app.set_discover_trending_items(ModelRc::new(VecModel::from(trending)));
    app.set_discover_coming_soon_items(ModelRc::new(VecModel::from(coming_soon)));

    let mut seen_paths = HashSet::new();
    missing.posters.retain(|p| seen_paths.insert(p.clone()));
    let mut seen_hd = HashSet::new();
    missing.hd_backdrops.retain(|p| seen_hd.insert(p.clone()));
    missing
}

fn spawn_artwork_fetch(
    app: &AppWindow,
    missing: MissingArtwork,
    gen: u64,
    cached: Arc<Mutex<CachedDiscover>>,
    generation: Arc<AtomicU64>,
    handles: DiscoverHandles,
) {
    if missing.posters.is_empty() && missing.hd_backdrops.is_empty() {
        return;
    }
    let weak = app.as_weak();
    let rt = handles.rt.clone();
    rt.spawn(async move {
        if !missing.posters.is_empty() {
            download_posters(missing.posters).await;
        }
        for bp in missing.hd_backdrops {
            download_backdrop_hd(bp).await;
        }
        let _ = weak.upgrade_in_event_loop(move |app| {
            if generation.load(Ordering::SeqCst) != gen {
                return;
            }
            let guard = cached.lock().unwrap();
            if guard.loaded {
                let _ = apply_discover_models(&app, &guard, &handles);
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
            let Some(app) = weak.upgrade() else {
                return;
            };
            let has_key = handles.tmdb_api.active_key_source_label().is_some();
            app.set_discover_has_tmdb_key(has_key);

            if !has_key {
                {
                    let mut guard = cached.lock().unwrap();
                    guard.loaded = false;
                    guard.charts = DiscoverCharts::default();
                }
                app.set_discover_loading(false);
                app.set_discover_error("".into());
                app.set_discover_whats_new_items(ModelRc::new(VecModel::from(Vec::<
                    DiscoverItem,
                >::new())));
                app.set_discover_trending_items(ModelRc::new(VecModel::from(Vec::<
                    DiscoverItem,
                >::new())));
                app.set_discover_coming_soon_items(ModelRc::new(VecModel::from(Vec::<
                    DiscoverItem,
                >::new())));
                return;
            }

            if !force && cached.lock().unwrap().loaded {
                let guard = cached.lock().unwrap();
                let missing = apply_discover_models(&app, &guard, &handles);
                drop(guard);
                let gen = generation.load(Ordering::SeqCst);
                spawn_artwork_fetch(
                    &app,
                    missing,
                    gen,
                    cached.clone(),
                    generation.clone(),
                    handles.clone(),
                );
                return;
            }

            let gen = generation.fetch_add(1, Ordering::SeqCst) + 1;
            app.set_discover_loading(true);
            app.set_discover_error("".into());

            let weak = weak.clone();
            let cached = cached.clone();
            let generation = generation.clone();
            let handles = handles.clone();
            let rt = handles.rt.clone();
            rt.spawn(async move {
                let res = handles.tmdb_api.discover_charts().await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if generation.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    app.set_discover_loading(false);
                    match res {
                        Ok(charts) => {
                            let missing = {
                                let mut guard = cached.lock().unwrap();
                                guard.charts = charts;
                                guard.loaded = true;
                                apply_discover_models(&app, &guard, &handles)
                            };
                            spawn_artwork_fetch(
                                &app,
                                missing,
                                gen,
                                cached.clone(),
                                generation.clone(),
                                handles.clone(),
                            );
                        }
                        Err(err) => {
                            app.set_discover_error(
                                format!("Could not load What's New: {err}").into(),
                            );
                        }
                    }
                });
            });
        }
    });

    app.on_discover_filter_changed({
        let weak = app.as_weak();
        let cached = cached.clone();
        let generation = generation.clone();
        let handles = handles.clone();
        move |bucket| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let missing = {
                let mut guard = cached.lock().unwrap();
                guard.active_filter = bucket.to_string();
                if guard.loaded {
                    Some(apply_discover_models(&app, &guard, &handles))
                } else {
                    None
                }
            };
            if let Some(missing) = missing {
                let gen = generation.load(Ordering::SeqCst);
                spawn_artwork_fetch(
                    &app,
                    missing,
                    gen,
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
        let handles = handles;
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let guard = cached.lock().unwrap();
            if guard.loaded {
                let _ = apply_discover_models(&app, &guard, &handles);
            }
        }
    });
}
