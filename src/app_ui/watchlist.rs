use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::Services;
use crate::putio::watchlist::{Entry, MediaKind};
use crate::sync::watchlist_sync::WatchlistSyncEvent;
use crate::{AppWindow, WatchlistItem};

fn model(rows: Vec<WatchlistItem>) -> ModelRc<WatchlistItem> {
    ModelRc::new(VecModel::from(rows))
}

fn row(entry: Entry) -> WatchlistItem {
    WatchlistItem {
        tmdb_id: entry.tmdb_id,
        is_tv: entry.kind == MediaKind::Tv,
        title: entry.title.into(),
        year: entry.year.into(),
        saved: true,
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

fn apply_entries(app: &AppWindow, entries: Vec<Entry>) {
    app.set_watchlist_items(model(entries.into_iter().map(row).collect()));
    mark_saved(app);
}

pub(crate) fn clear_ui(app: &AppWindow) {
    app.set_watchlist_syncing(false);
    app.set_watchlist_status("".into());
    apply_entries(app, vec![]);
}

pub(super) fn install(app: &AppWindow, services: &Services) {
    app.set_watchlist_enabled(services.config.watchlist_enabled());
    let current_token = services.config.oauth_token();
    let _ = services
        .watchlist_sync
        .ensure_account_for_token(&current_token);
    apply_entries(app, services.watchlist_sync.visible_entries());
    app.set_watchlist_syncing(services.watchlist_sync.is_syncing());

    {
        let weak = app.as_weak();
        let config = services.config.clone();
        let sync = services.watchlist_sync.clone();
        services.watchlist_sync.set_listener(move |event| {
            let weak = weak.clone();
            let config = config.clone();
            let sync = sync.clone();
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
                        apply_entries(&app, sync.visible_entries());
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

    app.on_watchlist_refresh({
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                // Immediately render cached local entries before background sync lands.
                apply_entries(&app, sync.visible_entries());
                app.set_watchlist_status("".into());
            }
            sync.sync_background();
        }
    });

    for adding in [true, false] {
        let weak = app.as_weak();
        let sync = services.watchlist_sync.clone();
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
                    apply_entries(&app, entries);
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
                            let mut rows = Vec::new();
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
                                    rows.push(WatchlistItem {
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
                                    });
                                }
                                if let Some(s) = show {
                                    rows.push(WatchlistItem {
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
                                    });
                                }
                            }
                            app.set_watchlist_results(model(rows));
                            mark_saved(&app);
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
