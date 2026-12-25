//! UI bridge: Slint callbacks, view models, and presentation helpers. Domain modules stay free of
//! generated Slint types.

pub(crate) mod auth;
mod discover;
mod downloads;
mod episode_playback;
pub(crate) mod files;
pub(crate) mod magnets;
pub(crate) mod media;
mod media_library;
pub(crate) mod metadata_ui;
pub(crate) mod models;
mod movie;
mod ratings;
mod search;
pub(crate) mod settings;
pub(crate) mod state;
pub(crate) mod toast;
pub(crate) mod transfers;
pub(crate) mod tv_show;
pub(crate) mod updates;
pub(crate) mod util;
mod watchlist;

use std::rc::Rc;
use std::sync::Arc;

use slint::ComponentHandle;
use tokio::runtime::Runtime;

use crate::metadata as meta_api;
use crate::player;
use crate::putio::PutioClient;
use crate::storage::config::ConfigStore;
use crate::storage::file_state::FileStateStore;
use crate::storage::files_store::FilesStore;
use crate::storage::imdb_store::ImdbStore;
use crate::storage::matched_store::MatchedStore;
use crate::storage::tmdb_store::TMDBStore;
use crate::storage::track_prefs::TrackPrefsStore;
use crate::storage::tvmaze_store::TVMazeStore;
use crate::storage::watchlist_store::WatchlistStore;
use crate::AppWindow;

pub(crate) use models::UiModels;
pub(crate) use state::UiState;

pub(crate) const VIEW_LOADING: i32 = 0;
pub(crate) const VIEW_SPLASH: i32 = 1;
pub(crate) const VIEW_CODE: i32 = 2;
pub(crate) const VIEW_FILES: i32 = 3;
pub(crate) const VIEW_MEDIA: i32 = 4;
pub(crate) const VIEW_TV_SHOW: i32 = 8;
pub(crate) const VIEW_MOVIE: i32 = 10;
pub(crate) const VIEW_TORRENTS: i32 = 12;
pub(crate) const VIEW_DOWNLOADS: i32 = 13;
pub(crate) const VIEW_PLAYER: i32 = 7;
pub(crate) const VIEW_SPLASH_AFTER_RESET: i32 = VIEW_SPLASH;

/// Runtime services and API clients (not Slint-specific).
pub(crate) struct Services {
    pub config: Arc<ConfigStore>,
    pub files_store: Arc<FilesStore>,
    pub matched_store: Arc<MatchedStore>,
    pub tmdb_store: Arc<TMDBStore>,
    pub tvmaze_store: Arc<TVMazeStore>,
    pub imdb_store: Arc<ImdbStore>,
    pub metadata_api: Arc<meta_api::MetadataAPI>,
    pub tmdb_api: Arc<meta_api::TMDBAPI>,
    pub mdblist_api: Arc<meta_api::MDBListAPI>,
    pub tvmaze_api: Arc<meta_api::TVMazeAPI>,
    pub file_state: Arc<std::sync::RwLock<FileStateStore>>,
    pub watch_sync: Arc<crate::sync::watch_session::WatchSyncService>,
    pub watchlist_store: Arc<std::sync::RwLock<WatchlistStore>>,
    pub watchlist_sync: Arc<crate::sync::watchlist_sync::WatchlistSyncService>,
    pub track_prefs: Arc<std::sync::RwLock<TrackPrefsStore>>,
    pub downloads: Arc<crate::downloads::DownloadService>,
    pub client: PutioClient,
    pub rt: Arc<Runtime>,
}

/// Everything needed to register UI callbacks for one `AppWindow` instance.
pub(crate) struct UiCtx {
    pub services: Services,
    pub state: UiState,
    pub models: UiModels,
    pub embedded_player: player::EmbeddedPlayer,
}

pub(crate) fn install(app: &AppWindow, ctx: &UiCtx) {
    let weak = app.as_weak();
    let request_refresh: Rc<dyn Fn()> = Rc::new({
        let weak = weak.clone();
        move || {
            if let Some(a) = weak.upgrade() {
                a.invoke_request_refresh();
            }
        }
    });

    let metadata_refresh: Rc<dyn Fn()> = Rc::new({
        let weak = weak.clone();
        let metadata_model = ctx.models.metadata.clone();
        let metadata_state = ctx.state.metadata_state.clone();
        let tree = ctx.state.tree.clone();
        let matched_store = ctx.services.matched_store.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                self::metadata_ui::refresh_metadata_ui(
                    &app,
                    &metadata_model,
                    &metadata_state,
                    &tree,
                    &matched_store,
                );
            }
        }
    });

    let media_refresh: Rc<dyn Fn()> = Rc::new({
        let weak = weak.clone();
        let media_movies = ctx.models.media_movies.clone();
        let media_shows = ctx.models.media_shows.clone();
        let media_resume = ctx.models.media_resume.clone();
        let media_hero_badges = ctx.models.media_hero_badges.clone();
        let artwork = ctx.state.media_artwork.clone();
        let all_movies = ctx.state.media_all_movies.clone();
        let all_shows = ctx.state.media_all_shows.clone();
        let all_resume = ctx.state.media_all_resume.clone();
        let media_file_state = ctx.state.media_file_state.clone();
        let media_tv_episode_ids = ctx.state.media_tv_episode_ids.clone();
        let tree = ctx.state.tree.clone();
        let matched_store = ctx.services.matched_store.clone();
        let tmdb_store = ctx.services.tmdb_store.clone();
        let tvmaze_store = ctx.services.tvmaze_store.clone();
        let imdb_store = ctx.services.imdb_store.clone();
        let file_state = ctx.services.file_state.clone();
        let rt = ctx.services.rt.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let media_models = self::media::MediaModelRefs {
                movies: &media_movies,
                shows: &media_shows,
                resume: &media_resume,
                hero_badges: &media_hero_badges,
            };
            let media_cache = self::media::MediaCacheRefs {
                artwork: &artwork,
                movies: &all_movies,
                shows: &all_shows,
                resume: &all_resume,
                file_state: &media_file_state,
                tv_episode_ids: &media_tv_episode_ids,
            };
            let missing = self::media::refresh_media_ui(
                &app,
                &media_models,
                &media_cache,
                &tree,
                &matched_store,
                &tmdb_store,
                &tvmaze_store,
                &imdb_store,
                &file_state,
            );
            let queued: Vec<_> = {
                let mut state = artwork.lock().unwrap();
                missing
                    .into_iter()
                    .filter(|path| {
                        if state.can_queue(path) {
                            state.pending.insert(path.clone());
                            true
                        } else {
                            false
                        }
                    })
                    .collect()
            };
            if !queued.is_empty() {
                let weak = weak.clone();
                let artwork = artwork.clone();
                rt.spawn(async move {
                    // Bound concurrent requests (the artwork client pools its connections).
                    // Finished posters are coalesced: the first completion in a window schedules
                    // one flush that patches only the affected rows, never a full rebuild.
                    let sem = Arc::new(tokio::sync::Semaphore::new(6));
                    let mut jobs = tokio::task::JoinSet::new();
                    for path in queued {
                        let sem = sem.clone();
                        let artwork = artwork.clone();
                        let weak = weak.clone();
                        jobs.spawn(async move {
                            let permit = sem.acquire().await.unwrap();
                            let downloaded =
                                self::media::download_posters(vec![path.clone()]).await;
                            drop(permit);
                            let schedule_flush = artwork.lock().unwrap().complete(path, downloaded);
                            if schedule_flush {
                                tokio::time::sleep(self::media::ARTWORK_FLUSH_DELAY).await;
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    self::media::flush_completed_artwork(&app, &artwork);
                                });
                            }
                        });
                    }
                    while jobs.join_next().await.is_some() {}
                });
            }
        }
    });

    files::install(
        app,
        &ctx.state,
        &ctx.models,
        &ctx.services,
        request_refresh.clone(),
        &ctx.services.rt,
        &ctx.embedded_player,
    );

    settings::install(
        app,
        &ctx.state,
        &ctx.services,
        request_refresh.clone(),
        &ctx.services.rt,
    );

    search::install(app, &ctx.state, &ctx.models, &ctx.services, request_refresh);

    watchlist::install(app, &ctx.services);
    discover::install(app, &ctx.services, &ctx.state);
    auth::install(app, &ctx.services, &ctx.state, &ctx.services.rt);
    transfers::install(app, &ctx.services, &ctx.state, &ctx.services.rt);
    magnets::install(app, &ctx.services, &ctx.state, &ctx.services.rt);
    updates::install(app, &ctx.services.rt);

    metadata_ui::install(
        app,
        metadata_refresh.clone(),
        &ctx.services,
        &ctx.state,
        &ctx.models,
        &ctx.services.rt,
    );

    media::install(
        app,
        media_refresh,
        &ctx.services,
        &ctx.state,
        &ctx.models,
        &ctx.services.rt,
        &ctx.embedded_player,
    );

    movie::install(app, &ctx.services);
    downloads::install(app, &ctx.services, &ctx.state, &ctx.embedded_player);

    tv_show::install(
        app,
        &ctx.services,
        &ctx.state,
        &ctx.models,
        &ctx.services.rt,
        &ctx.embedded_player,
    );
}
