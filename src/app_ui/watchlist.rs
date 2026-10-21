use super::Services;
use crate::putio::watchlist::{self, Entry, MediaKind};
use crate::{AppWindow, WatchlistItem};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::rc::Rc;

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
pub(super) fn install(app: &AppWindow, services: &Services) {
    app.set_watchlist_enabled(services.config.watchlist_enabled());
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
    let update: Rc<dyn Fn(Option<Entry>)> = Rc::new({
        let weak = app.as_weak();
        let config = services.config.clone();
        let client = services.client.clone();
        let rt = services.rt.clone();
        move |change| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            if app.get_watchlist_busy() {
                return;
            }
            app.set_watchlist_busy(true);
            app.set_watchlist_status("".into());
            let token = config.oauth_token();
            let config = config.clone();
            let client = client.clone();
            let weak = weak.clone();
            rt.spawn(async move {
                let result = watchlist::sync(&client, &token, change).await;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.set_watchlist_busy(false);
                    if config.oauth_token() != token {
                        app.set_watchlist_items(model(vec![]));
                        app.set_watchlist_results(model(vec![]));
                        return;
                    }
                    match result {
                        Ok(entries) => {
                            app.set_watchlist_items(model(entries.into_iter().map(row).collect()));
                            mark_saved(&app);
                        }
                        Err(e) => app.set_watchlist_status(
                            format!(
                                "Could not sync watchlist: {e}. Check your connection and retry."
                            )
                            .into(),
                        ),
                    }
                });
            });
        }
    });
    app.on_watchlist_refresh({
        let update = update.clone();
        move || update(None)
    });
    for adding in [true, false] {
        let weak = app.as_weak();
        let update = update.clone();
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
            update(Some(Entry {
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
            }));
        };
        if adding {
            app.on_watchlist_add(callback);
        } else {
            app.on_watchlist_remove(callback);
        }
    }
    app.on_watchlist_search({
        let weak = app.as_weak();
        let api = services.tmdb_api.clone();
        let rt = services.rt.clone();
        let config = services.config.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            if app.get_watchlist_busy() {
                return;
            }
            let query = app.get_watchlist_query().trim().to_owned();
            app.set_watchlist_results(model(vec![]));
            app.set_watchlist_status("".into());
            app.set_watchlist_searched(!query.is_empty());
            if query.is_empty() {
                return;
            }
            app.set_watchlist_busy(true);
            let weak = weak.clone();
            let api = api.clone();
            let config = config.clone();
            let token = config.oauth_token();
            rt.spawn(async move {
                let result =
                    tokio::try_join!(api.search_movie(&query, 1), api.search_tv(&query, 1));
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.set_watchlist_busy(false);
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
