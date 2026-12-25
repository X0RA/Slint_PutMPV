#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::sync::{Arc, RwLock};

use anyhow::Result;
use tokio::runtime::Runtime;

use putio::PutioClient;
use storage::config::ConfigStore;
use storage::file_state::FileStateStore;
use storage::files_store::FilesStore;
use storage::imdb_store::ImdbStore;
use storage::matched_store::MatchedStore;
use storage::tmdb_store::TMDBStore;
use storage::track_prefs::TrackPrefsStore;
use storage::tvmaze_store::TVMazeStore;
use storage::watchlist_store::WatchlistStore;

mod app_ui;
mod downloads;
mod fileparser;
mod metadata;
mod player;
mod putio;
mod segments;
mod storage;
mod subtitles;
mod sync;

slint::include_modules!();

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,putmpv=debug".into()),
        )
        .init();

    let config = Arc::new(ConfigStore::load()?);
    let files_store = Arc::new(FilesStore::load()?);
    let matched_store = Arc::new(MatchedStore::load()?);
    let tmdb_store = Arc::new(TMDBStore::load()?);
    let tvmaze_store = Arc::new(TVMazeStore::load()?);
    let imdb_store = Arc::new(ImdbStore::load()?);
    let tmdb_api = Arc::new(metadata::TMDBAPI::new(config.clone(), tmdb_store.clone()));
    let mdblist_api = Arc::new(metadata::MDBListAPI::new(config.clone()));
    let tvmaze_api = Arc::new(metadata::TVMazeAPI::new(tvmaze_store.clone()));
    let metadata_api = Arc::new(metadata::MetadataAPI::new(
        matched_store.clone(),
        tmdb_api.clone(),
        tvmaze_api.clone(),
        Arc::new(metadata::ImdbRatingsAPI::new(imdb_store.clone())),
    ));
    let file_state = Arc::new(RwLock::new(FileStateStore::load()?));
    let watchlist_store = Arc::new(RwLock::new(WatchlistStore::load()?));
    let track_prefs = Arc::new(RwLock::new(TrackPrefsStore::load()?));
    let client = PutioClient::new();
    let rt = Arc::new(Runtime::new()?);
    let watch_sync = sync::watch_session::WatchSyncService::new(
        file_state.clone(),
        client.clone(),
        config.clone(),
        rt.clone(),
    );
    let downloads = downloads::DownloadService::load(
        &storage::config_dir()?,
        config.clone(),
        client.clone(),
        files_store.clone(),
        rt.clone(),
    )?;
    let watchlist_sync = sync::watchlist_sync::WatchlistSyncService::new(
        watchlist_store.clone(),
        client.clone(),
        config.clone(),
        rt.clone(),
    );

    player::select_graphics_backend()?;
    let app = AppWindow::new()?;
    app.set_app_version(env!("PUTMPV_DISPLAY_VERSION").into());
    app.set_files_mode(config.files_mode());
    app.set_files_sort(config.files_sort());
    app.set_files_sort_descending(config.files_sort_descending());
    app.set_auto_metadata_fetch_enabled(config.auto_metadata_fetch());
    app.set_view(app_ui::VIEW_LOADING);
    app.set_loading_message("Checking sign-in…".into());

    let playback_metadata = player::PlaybackMetadataStores {
        files: files_store.clone(),
        matched: matched_store.clone(),
        tmdb: tmdb_store.clone(),
        tvmaze: tvmaze_store.clone(),
        library: downloads.library.clone(),
    };
    let embedded_player = player::EmbeddedPlayer::install(
        &app,
        client.clone(),
        config.clone(),
        rt.clone(),
        watch_sync.clone(),
        Arc::new(segments::Service::new(tmdb_api.clone())),
        playback_metadata,
        track_prefs.clone(),
        app_ui::VIEW_PLAYER,
        app_ui::VIEW_FILES,
    );

    let models = app_ui::UiModels::new_and_bind(&app);
    let state = app_ui::UiState::new();

    app.set_detail_item(app_ui::files::empty_file_item());

    let services = app_ui::Services {
        config,
        files_store,
        matched_store,
        tmdb_store,
        tvmaze_store,
        imdb_store,
        metadata_api,
        tmdb_api,
        mdblist_api,
        tvmaze_api,
        file_state,
        watch_sync,
        watchlist_store,
        watchlist_sync,
        track_prefs,
        downloads,
        client,
        rt: rt.clone(),
    };

    let ctx = app_ui::UiCtx {
        services,
        state,
        models,
        embedded_player,
    };

    app_ui::install(&app, &ctx);
    {
        let weak = app.as_weak();
        ctx.services.watch_sync.set_refresh_notifier(move || {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    player::refresh_watch_state_views(&app);
                }
            });
        });
    }
    app_ui::auth::run_startup(&app, &ctx.services, &ctx.state, &ctx.services.rt);

    app.run()?;
    ctx.embedded_player.stop();
    ctx.embedded_player.flush_settings();
    ctx.services.downloads.shutdown_blocking();
    ctx.services.watch_sync.shutdown_blocking();
    ctx.services.watchlist_sync.shutdown_blocking();
    if let Err(e) = ctx.services.tmdb_store.flush() {
        tracing::warn!("could not save the TMDB cache: {e:#}");
    }
    drop(rt);
    Ok(())
}
