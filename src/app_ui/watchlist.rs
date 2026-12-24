use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::discover::tmdb_genre_names;
use super::media::{download_posters, load_cached_poster};
use super::Services;
use crate::metadata::tmdb::{MovieDetails, TVSeriesDetails, TMDBAPI};
use crate::putio::watchlist::{Entry, MediaKind};
use crate::storage::tmdb_store::{TMDBCache, TMDBStore};
use crate::sync::watchlist_sync::{WatchlistSyncEvent, WatchlistSyncService};
use crate::{AppWindow, WatchlistItem};

fn model(rows: Vec<WatchlistItem>) -> ModelRc<WatchlistItem> {
    ModelRc::new(VecModel::from(rows))
}

#[derive(Default)]
struct CachedMeta {
    poster_path: String,
    rating: String,
    genres: String,
    overview: String,
    found_in_cache: bool,
}

fn lookup_cached_meta(cache: &TMDBCache, tmdb_id: i32, is_tv: bool) -> CachedMeta {
    let key = tmdb_id.to_string();
    let bucket = if is_tv { &cache.tv } else { &cache.movies };
    let Some(sub) = bucket.get(&key) else {
        return CachedMeta::default();
    };
    let Some(entry) = sub.get("details_en-US").or_else(|| {
        sub.iter()
            .find(|(k, _)| k.starts_with("details"))
            .map(|(_, v)| v)
    }) else {
        return CachedMeta::default();
    };

    if is_tv {
        if let Ok(d) = serde_json::from_value::<TVSeriesDetails>(entry.data.clone()) {
            let genres = d
                .genres
                .iter()
                .filter(|g| !g.name.is_empty())
                .take(2)
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return CachedMeta {
                poster_path: d.poster_path,
                rating: if d.vote_average > 0.05 {
                    format!("{:.1}", d.vote_average)
                } else {
                    String::new()
                },
                genres,
                overview: d.overview.trim().to_string(),
                found_in_cache: true,
            };
        }
    } else if let Ok(d) = serde_json::from_value::<MovieDetails>(entry.data.clone()) {
        let genres = d
            .genres
            .iter()
            .filter(|g| !g.name.is_empty())
            .take(2)
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return CachedMeta {
            poster_path: d.poster_path,
            rating: if d.vote_average > 0.05 {
                format!("{:.1}", d.vote_average)
            } else {
                String::new()
            },
            genres,
            overview: d.overview.trim().to_string(),
            found_in_cache: true,
        };
    }

    CachedMeta::default()
}

fn row_with_cache(
    entry: &Entry,
    cache: &TMDBCache,
    missing_details: &mut Vec<(i32, bool)>,
    missing_posters: &mut Vec<String>,
) -> WatchlistItem {
    let is_tv = entry.kind == MediaKind::Tv;
    let meta = lookup_cached_meta(cache, entry.tmdb_id, is_tv);
    if !meta.found_in_cache && entry.tmdb_id > 0 {
        missing_details.push((entry.tmdb_id, is_tv));
    }
    let poster = if meta.poster_path.is_empty() {
        Default::default()
    } else if let Some(img) = load_cached_poster(&meta.poster_path) {
        img
    } else {
        missing_posters.push(meta.poster_path);
        Default::default()
    };

    WatchlistItem {
        tmdb_id: entry.tmdb_id,
        is_tv,
        title: entry.title.as_str().into(),
        year: entry.year.as_str().into(),
        saved: true,
        poster,
        rating: meta.rating.into(),
        genres: meta.genres.into(),
        overview: meta.overview.into(),
    }
}

fn mark_saved(app: &AppWindow) {
    let items = app.get_watchlist_items();
    app.set_watchlist_results(model(
        app.get_watchlist_results()
            .iter()
            .map(|mut r| {
                r.saved = items
                    .iter()
                    .any(|i| i.tmdb_id == r.tmdb_id && i.is_tv == r.is_tv);
                r
            })
            .collect(),
    ));
}

#[derive(Clone)]
struct WatchlistMetaHandles {
    tmdb_api: Arc<TMDBAPI>,
    tmdb_store: Arc<TMDBStore>,
    sync: Arc<WatchlistSyncService>,
    rt: Arc<tokio::runtime::Runtime>,
    attempted: Arc<Mutex<HashSet<(i32, bool)>>>,
}

fn apply_entries(app: &AppWindow, entries: Vec<Entry>, handles: Option<&WatchlistMetaHandles>) {
    let total = entries.len() as i32;
    let tv = entries.iter().filter(|e| e.kind == MediaKind::Tv).count() as i32;
    let movies = total - tv;
    app.set_watchlist_total_count(total);
    app.set_watchlist_movie_count(movies);
    app.set_watchlist_tv_count(tv);

    let mut missing_details = Vec::new();
    let mut missing_posters = Vec::new();
    let filter = app.get_watchlist_filter();
    let sort = app.get_watchlist_sort();
    let query = app.get_watchlist_query_filter().trim().to_ascii_lowercase();
    let visible = entries
        .iter()
        .filter(|e| match filter {
            1 => e.kind == MediaKind::Movie,
            2 => e.kind == MediaKind::Tv,
            _ => true,
        })
        .filter(|e| {
            query.is_empty()
                || e.title.to_ascii_lowercase().contains(&query)
                || e.year.to_ascii_lowercase().contains(&query)
        })
        .collect::<Vec<_>>();
    let mut rows = |cache: &TMDBCache| {
        visible
            .iter()
            .map(|e| row_with_cache(e, cache, &mut missing_details, &mut missing_posters))
            .collect::<Vec<WatchlistItem>>()
    };
    let mut filtered = match handles {
        Some(h) => h.tmdb_store.with_cache(&mut rows),
        None => rows(&TMDBCache::default()),
    };
    match sort {
        1 => filtered.sort_by(|a, b| {
            a.title
                .to_ascii_lowercase()
                .cmp(&b.title.to_ascii_lowercase())
        }),
        2 => filtered.sort_by(|a, b| b.year.as_str().cmp(a.year.as_str())),
        3 => filtered.sort_by(|a, b| {
            let ra = a.rating.as_str().parse::<f64>().unwrap_or(-1.0);
            let rb = b.rating.as_str().parse::<f64>().unwrap_or(-1.0);
            rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
        }),
        _ => {} // 0 = Recently added (sync order)
    }
    app.set_watchlist_items(model(filtered));
    mark_saved(app);

    // Keep open detail modal's watchlist badge synced when toggling watchlist.
    let mut detail = app.get_discover_detail();
    if detail.open && detail.tmdb_id > 0 {
        let now_saved = entries
            .iter()
            .any(|e| e.tmdb_id == detail.tmdb_id && (e.kind == MediaKind::Tv) == detail.is_tv);
        if detail.in_watchlist != now_saved {
            detail.in_watchlist = now_saved;
            app.set_discover_detail(detail);
        }
    }

    let Some(handles) = handles else {
        return;
    };
    if handles.tmdb_api.active_key_source_label().is_none() {
        return;
    }

    let to_fetch_details: Vec<(i32, bool)> = {
        let mut attempted = handles.attempted.lock().unwrap();
        missing_details
            .into_iter()
            .filter(|key| attempted.insert(*key))
            .collect()
    };

    let mut seen_posters = HashSet::new();
    missing_posters.retain(|p| seen_posters.insert(p.clone()));

    if to_fetch_details.is_empty() && missing_posters.is_empty() {
        return;
    }

    let weak = app.as_weak();
    let handles = handles.clone();
    let rt = handles.rt.clone();
    rt.spawn(async move {
        let mut newly_found_posters = missing_posters;
        for (id, is_tv) in to_fetch_details {
            let poster = if is_tv {
                handles
                    .tmdb_api
                    .get_tv_series_details(id)
                    .await
                    .ok()
                    .map(|d| d.poster_path)
            } else {
                handles
                    .tmdb_api
                    .get_movie_details(id)
                    .await
                    .ok()
                    .map(|d| d.poster_path)
            };
            if let Some(p) = poster {
                if !p.is_empty() && !newly_found_posters.contains(&p) {
                    newly_found_posters.push(p);
                }
            }
        }
        if !newly_found_posters.is_empty() {
            download_posters(newly_found_posters).await;
        }
        let _ = weak.upgrade_in_event_loop(move |app| {
            apply_entries(&app, handles.sync.visible_entries(), Some(&handles));
        });
    });
}

pub(crate) fn clear_ui(app: &AppWindow) {
    app.set_watchlist_syncing(false);
    app.set_watchlist_status("".into());
    apply_entries(app, vec![], None);
}

pub(super) fn install(app: &AppWindow, services: &Services) {
    let handles = WatchlistMetaHandles {
        tmdb_api: services.tmdb_api.clone(),
        tmdb_store: services.tmdb_store.clone(),
        sync: services.watchlist_sync.clone(),
        rt: services.rt.clone(),
        attempted: Arc::new(Mutex::new(HashSet::new())),
    };

    app.set_watchlist_enabled(services.config.watchlist_enabled());
    let current_token = services.config.oauth_token();
    let _ = services
        .watchlist_sync
        .ensure_account_for_token(&current_token);
    apply_entries(
        app,
        services.watchlist_sync.visible_entries(),
        Some(&handles),
    );
    app.set_watchlist_syncing(services.watchlist_sync.is_syncing());
    app.set_watchlist_local(services.watchlist_sync.is_local());

    {
        let weak = app.as_weak();
        let config = services.config.clone();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        services.watchlist_sync.set_listener(move |event| {
            let weak = weak.clone();
            let config = config.clone();
            let sync = sync.clone();
            let handles = handles.clone();
            let _ = weak.upgrade_in_event_loop(move |app| {
                if let WatchlistSyncEvent::Unauthorized { generation } = event {
                    if generation != sync.generation() || !config.oauth_token().is_empty() {
                        return;
                    }
                    clear_ui(&app);
                    app.set_watchlist_results(model(vec![]));
                    app.set_loading_error(false);
                    if app.get_view() == super::VIEW_PLAYER {
                        app.invoke_player_close();
                    }
                    app.set_view(super::VIEW_SPLASH);
                    return;
                }
                if config.oauth_token().is_empty() {
                    clear_ui(&app);
                    app.set_watchlist_results(model(vec![]));
                    return;
                }
                match event {
                    WatchlistSyncEvent::SyncStarted { generation } => {
                        if generation == sync.generation() {
                            app.set_watchlist_syncing(true);
                        }
                    }
                    WatchlistSyncEvent::Synced { generation } => {
                        if generation != sync.generation() {
                            return;
                        }
                        app.set_watchlist_syncing(false);
                        app.set_watchlist_status("".into());
                        // Always render from the live store so a queued callback can never
                        // overwrite a newer optimistic edit.
                        apply_entries(&app, sync.visible_entries(), Some(&handles));
                    }
                    WatchlistSyncEvent::SyncError {
                        generation,
                        message,
                    } => {
                        if generation != sync.generation() {
                            return;
                        }
                        app.set_watchlist_syncing(false);
                        app.set_watchlist_status(message.into());
                    }
                    WatchlistSyncEvent::Unauthorized { .. } => unreachable!(),
                }
            });
        });
    }

    app.on_watchlist_enabled_changed({
        let weak = app.as_weak();
        let config = services.config.clone();
        move |enabled| {
            if let Some(app) = weak.upgrade() {
                match config.set_watchlist_enabled(enabled) {
                    Ok(()) => {
                        app.set_watchlist_enabled(enabled);
                        if !enabled && app.get_view() == 11 {
                            app.set_view(6);
                        }
                    }
                    Err(e) => {
                        app.set_tmdb_status(format!("Could not save watchlist setting: {e}").into())
                    }
                }
            }
        }
    });

    app.on_watchlist_filter_changed({
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        move |filter| {
            if let Some(app) = weak.upgrade() {
                app.set_watchlist_filter(filter);
                apply_entries(&app, sync.visible_entries(), Some(&handles));
            }
        }
    });

    app.on_watchlist_sort_changed({
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        move |sort| {
            if let Some(app) = weak.upgrade() {
                app.set_watchlist_sort(sort);
                apply_entries(&app, sync.visible_entries(), Some(&handles));
            }
        }
    });

    app.on_watchlist_query_filter_changed({
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                apply_entries(&app, sync.visible_entries(), Some(&handles));
            }
        }
    });

    app.on_watchlist_refresh({
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                // Allow retrying previously uncached items if key was newly configured.
                handles.attempted.lock().unwrap().clear();
                // Immediately render cached local entries before background sync lands.
                apply_entries(&app, sync.visible_entries(), Some(&handles));
                app.set_watchlist_status("".into());
                app.set_watchlist_local(sync.is_local());
                // A sync dropped by a profile change reports nothing back.
                app.set_watchlist_syncing(sync.is_syncing() && !sync.is_local());
            }
            sync.sync_background();
        }
    });

    app.on_discover_add_watchlist({
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        move |tmdb_id, is_tv, title, year| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let kind = if is_tv {
                MediaKind::Tv
            } else {
                MediaKind::Movie
            };
            let already_saved = sync
                .visible_entries()
                .iter()
                .any(|i| i.tmdb_id == tmdb_id && (i.kind == MediaKind::Tv) == is_tv);
            let entry = Entry {
                tmdb_id,
                kind,
                title: title.to_string(),
                year: year.to_string(),
                updated_ms: 0,
                deleted: already_saved,
            };
            match sync.apply_optimistic(entry) {
                Ok(entries) => {
                    app.set_watchlist_status("".into());
                    apply_entries(&app, entries, Some(&handles));
                    app.invoke_discover_refresh(false);
                }
                Err(e) => {
                    app.set_watchlist_status(
                        format!("Could not save watchlist change locally: {e}").into(),
                    );
                }
            }
        }
    });

    for adding in [true, false] {
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        let handles = handles.clone();
        let callback = move |index: i32| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let rows = if adding {
                app.get_watchlist_results()
            } else {
                app.get_watchlist_items()
            };
            let Some(item) = usize::try_from(index).ok().and_then(|i| rows.row_data(i)) else {
                return;
            };
            let entry = Entry {
                tmdb_id: item.tmdb_id,
                kind: if item.is_tv {
                    MediaKind::Tv
                } else {
                    MediaKind::Movie
                },
                title: item.title.to_string(),
                year: item.year.to_string(),
                updated_ms: 0,
                deleted: !adding,
            };
            match sync.apply_optimistic(entry) {
                Ok(entries) => {
                    app.set_watchlist_status("".into());
                    apply_entries(&app, entries, Some(&handles));
                    app.invoke_discover_refresh(false);
                }
                Err(e) => {
                    app.set_watchlist_status(
                        format!("Could not save watchlist change locally: {e}").into(),
                    );
                }
            }
        };
        if adding {
            app.on_watchlist_add(callback);
        } else {
            app.on_watchlist_remove(callback);
        }
    }

    let search_generation = Arc::new(AtomicU64::new(0));
    app.on_watchlist_search({
        let weak = app.as_weak();
        let api = services.tmdb_api.clone();
        let rt = services.rt.clone();
        let config = services.config.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let query = app.get_watchlist_query().trim().to_owned();
            let generation = search_generation.fetch_add(1, Ordering::SeqCst) + 1;
            app.set_watchlist_results(model(vec![]));
            app.set_watchlist_status("".into());
            app.set_watchlist_searched(!query.is_empty());
            if query.is_empty() {
                app.set_watchlist_searching(false);
                return;
            }
            app.set_watchlist_searching(true);
            let weak = weak.clone();
            let api = api.clone();
            let config = config.clone();
            let rt_bg = rt.clone();
            let token = config.oauth_token();
            let search_generation = search_generation.clone();
            rt.spawn(async move {
                let result =
                    tokio::try_join!(api.search_movie(&query, 1), api.search_tv(&query, 1));
                let _ = weak.upgrade_in_event_loop(move |app| {
                    if search_generation.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    app.set_watchlist_searching(false);
                    if config.oauth_token() != token {
                        return;
                    }
                    match result {
                        Ok((movies, shows)) => {
                            let mut raw_rows: Vec<(WatchlistItem, String)> = Vec::new();
                            let mut missing_posters = Vec::new();
                            let mut movies = movies.into_iter();
                            let mut shows = shows.into_iter();
                            // Interleave TMDB's ranked movie and TV matches.
                            loop {
                                let movie = movies.next();
                                let show = shows.next();
                                if movie.is_none() && show.is_none() {
                                    break;
                                }
                                if let Some(m) = movie {
                                    let poster = if m.poster_path.is_empty() {
                                        Default::default()
                                    } else if let Some(img) = load_cached_poster(&m.poster_path) {
                                        img
                                    } else {
                                        missing_posters.push(m.poster_path.clone());
                                        Default::default()
                                    };
                                    raw_rows.push((
                                        WatchlistItem {
                                            tmdb_id: m.id,
                                            title: m.title.into(),
                                            year: m
                                                .release_date
                                                .chars()
                                                .take(4)
                                                .collect::<String>()
                                                .into(),
                                            is_tv: false,
                                            saved: false,
                                            poster,
                                            rating: if m.vote_average > 0.05 {
                                                format!("{:.1}", m.vote_average).into()
                                            } else {
                                                "".into()
                                            },
                                            genres: tmdb_genre_names(&m.genre_ids).into(),
                                            overview: m.overview.trim().into(),
                                        },
                                        m.poster_path,
                                    ));
                                }
                                if let Some(s) = show {
                                    let poster = if s.poster_path.is_empty() {
                                        Default::default()
                                    } else if let Some(img) = load_cached_poster(&s.poster_path) {
                                        img
                                    } else {
                                        missing_posters.push(s.poster_path.clone());
                                        Default::default()
                                    };
                                    raw_rows.push((
                                        WatchlistItem {
                                            tmdb_id: s.id,
                                            title: s.name.into(),
                                            year: s
                                                .first_air_date
                                                .chars()
                                                .take(4)
                                                .collect::<String>()
                                                .into(),
                                            is_tv: true,
                                            saved: false,
                                            poster,
                                            rating: if s.vote_average > 0.05 {
                                                format!("{:.1}", s.vote_average).into()
                                            } else {
                                                "".into()
                                            },
                                            genres: tmdb_genre_names(&s.genre_ids).into(),
                                            overview: s.overview.trim().into(),
                                        },
                                        s.poster_path,
                                    ));
                                }
                            }

                            let poster_map: Vec<(i32, bool, String)> = raw_rows
                                .iter()
                                .filter(|(_, p)| !p.is_empty())
                                .map(|(r, p)| (r.tmdb_id, r.is_tv, p.clone()))
                                .collect();
                            let rows: Vec<WatchlistItem> =
                                raw_rows.into_iter().map(|(r, _)| r).collect();
                            app.set_watchlist_results(model(rows));
                            mark_saved(&app);

                            if !missing_posters.is_empty() {
                                let weak = app.as_weak();
                                let search_generation = search_generation.clone();
                                rt_bg.spawn(async move {
                                    download_posters(missing_posters).await;
                                    let _ = weak.upgrade_in_event_loop(move |app| {
                                        if search_generation.load(Ordering::SeqCst) != generation {
                                            return;
                                        }
                                        let patched: Vec<WatchlistItem> = app
                                            .get_watchlist_results()
                                            .iter()
                                            .map(|mut r| {
                                                if r.poster.size().width == 0 {
                                                    if let Some((_, _, path)) =
                                                        poster_map.iter().find(|(id, tv, _)| {
                                                            *id == r.tmdb_id && *tv == r.is_tv
                                                        })
                                                    {
                                                        if let Some(img) = load_cached_poster(path)
                                                        {
                                                            r.poster = img;
                                                        }
                                                    }
                                                }
                                                r
                                            })
                                            .collect();
                                        app.set_watchlist_results(model(patched));
                                    });
                                });
                            }
                        }
                        Err(e) => {
                            app.set_watchlist_searched(false);
                            app.set_watchlist_status(
                                format!("Search failed: {e}. Check your TMDB key in Settings.")
                                    .into(),
                            );
                        }
                    }
                });
            });
        }
    });
}
