use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, RwLock,
    },
    time::{Duration, Instant},
};

use i_slint_backend_winit::WinitWindowAccessor;
use libmpv2::{
    events::{Event, PropertyData},
    mpv_end_file_reason, Mpv,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::runtime::Runtime;
use tracing::warn;

use crate::downloads::library::{Lookup, Wanted};
use crate::putio::{self, PutioClient};
use crate::storage::config::ConfigStore;
use crate::storage::track_prefs::{
    assign_ordinals, TrackChoice, TrackMatch, TrackMetadata, TrackPrefsStore, TrackScope,
};
use crate::sync::watch_session::WatchSyncService;
use crate::{AppWindow, PlayerPlaylistItem, PlayerTrack};

use super::media_controls::{MediaCommand, MediaControlsWrapper};
use super::mpv_nodes;
use super::sleep_inhibitor::SleepInhibitor;
use super::{NativeDisplay, PlayerEngine, PlayerRenderer};

#[path = "context.rs"]
mod context;
pub use context::PlaybackMetadataStores;

#[path = "subtitles.rs"]
mod subtitles;

#[path = "segments.rs"]
mod segments;

type SharedMediaControls = Arc<Mutex<MediaControlsWrapper>>;
type SharedSleepInhibitor = Arc<Mutex<SleepInhibitor>>;

#[cfg(target_os = "windows")]
fn extract_hwnd(app: &AppWindow) -> Option<usize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let slint_handle = app.window().window_handle();
    let rwh = slint_handle.window_handle().ok()?;
    match rwh.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as usize),
        _ => None,
    }
}

#[cfg(not(target_os = "windows"))]
fn extract_hwnd(_app: &AppWindow) -> Option<usize> {
    None
}

#[derive(Default)]
struct PlayerPlaybackState {
    active: bool,
    subtitles: subtitles::Session,
    segments: segments::Session,
    tried_fallback: bool,
    /// put.io's stream of the original file, set while the downloaded copy plays.
    stream_url: Option<String>,
    fallback_url: Option<String>,
    last_subtitle_track: Option<SharedString>,
    current_scope: Option<TrackScope>,
    /// `resolve_item_context` finished (or failed) for the current item.
    context_ready: bool,
    /// Resume position passed to mpv's `loadfile` for the current item.
    start_position: Option<f64>,
    /// Track metadata from the last `track-list` read, so recording a user's
    /// track choice never has to query mpv synchronously on the UI thread.
    subtitle_meta: Vec<TrackMetadata>,
    audio_meta: Vec<TrackMetadata>,
    track_selection_rev: u64,
    queue: Vec<PlaybackQueueItem>,
    current_index: Option<usize>,
    /// Next-episode stream URL prefetched near the end of the current item:
    /// `(file_id, token, resolved_url, fetched_at)`.
    prefetched_url: Option<(u64, String, String, Instant)>,
    /// `file_id` of the next episode whose prefetch has already been kicked off.
    prefetch_started_for: Option<u64>,
}

const PREFETCH_URL_TTL: Duration = Duration::from_secs(600);
const PREFETCH_BEFORE_END_SECS: f64 = 180.0;
const LOCAL_LOOKUP_WAIT: Duration = Duration::from_secs(3);
const INITIAL_PULL_PLAYBACK_WAIT: Duration = Duration::from_secs(10);

/// Signalled (with the playback-state mutex) when an item's context resolves.
static CONTEXT_READY: Condvar = Condvar::new();
/// How long `FileLoaded` waits for the track-preference context before
/// restoring tracks with a file-only scope.
const CONTEXT_WAIT: Duration = Duration::from_millis(1500);
/// Library views skipped a refresh while the player was in front.
static WATCH_VIEWS_STALE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug)]
pub struct PlaybackQueueItem {
    pub file_id: u64,
    pub title: String,
    pub meta: String,
    pub episode: Option<crate::segments::EpisodeContext>,
}

#[derive(Clone)]
pub struct EmbeddedPlayer {
    engine: Option<Arc<PlayerEngine>>,
    settings: Rc<super::settings_ui::Controller>,
    playback_state: Arc<Mutex<PlayerPlaybackState>>,
    client: PutioClient,
    config: Arc<ConfigStore>,
    rt: Arc<Runtime>,
    watch_sync: Arc<WatchSyncService>,
    metadata_stores: PlaybackMetadataStores,
    player_view: i32,
    previous_view: Arc<Mutex<i32>>,
    media_controls: Option<SharedMediaControls>,
    sleep_inhibitor: SharedSleepInhibitor,
}

impl EmbeddedPlayer {
    #[allow(clippy::too_many_arguments)]
    pub fn install(
        app: &AppWindow,
        client: PutioClient,
        config: Arc<ConfigStore>,
        rt: Arc<Runtime>,
        watch_sync: Arc<WatchSyncService>,
        segments_service: Arc<crate::segments::Service>,
        metadata_stores: PlaybackMetadataStores,
        track_prefs: Arc<RwLock<TrackPrefsStore>>,
        player_view: i32,
        files_view: i32,
    ) -> Self {
        let engine = match PlayerEngine::with_config(&config.mpv_config()) {
            Ok(engine) => Some(Arc::new(engine)),
            Err(e) => {
                warn!("embedded mpv player unavailable: {e}");
                app.set_mpv_config_status(format!("Could not start mpv: {e:#}").into());
                None
            }
        };
        let settings = super::settings_ui::Controller::install(app, engine.clone(), config.clone());
        let playback_state = Arc::new(Mutex::new(PlayerPlaybackState::default()));

        let media_controls = engine
            .as_ref()
            .map(|engine| build_media_controls(app, engine.clone()));
        let sleep_inhibitor = Arc::new(Mutex::new(SleepInhibitor::for_window(app.as_weak())));

        if let Some(engine) = engine.clone() {
            register_renderer(app, engine, player_view);
        }
        if let Some(engine) = engine.clone() {
            register_events(
                app,
                engine,
                playback_state.clone(),
                client.clone(),
                config.clone(),
                rt.clone(),
                watch_sync.clone(),
                player_view,
                media_controls.clone(),
                sleep_inhibitor.clone(),
                segments_service,
                metadata_stores.clone(),
                track_prefs.clone(),
            );
        }
        if let Some(engine) = engine.clone() {
            register_callbacks(
                app,
                engine,
                playback_state.clone(),
                client.clone(),
                config.clone(),
                rt.clone(),
                watch_sync.clone(),
                track_prefs,
                metadata_stores.clone(),
                player_view,
            );
        }

        let player = Self {
            engine,
            settings,
            playback_state,
            client,
            config,
            rt,
            watch_sync,
            metadata_stores,
            player_view,
            previous_view: Arc::new(Mutex::new(files_view)),
            media_controls,
            sleep_inhibitor,
        };
        player.register_close(app);
        player
    }

    /// Stop playback and release session resources (for window close). The
    /// watch position is checkpointed before mpv unloads the file.
    pub fn stop(&self) {
        let was_active = {
            let mut state = self.playback_state.lock().unwrap();
            let was_active = state.active;
            state.active = false;
            state.queue.clear();
            state.current_index = None;
            state.subtitles.reset();
            state.segments.reset();
            was_active
        };
        CONTEXT_READY.notify_all();
        if was_active {
            self.watch_sync.on_session_end();
        }
        if let Some(engine) = self.engine.as_ref() {
            if let Err(e) = engine.stop() {
                warn!("could not stop embedded mpv playback: {e}");
            }
        }
        if let Some(mc) = self.media_controls.as_ref() {
            mc.lock().unwrap().release();
        }
        self.sleep_inhibitor.lock().unwrap().release();
    }

    pub fn flush_settings(&self) {
        if let Err(error) = self.settings.flush() {
            warn!("could not flush player settings: {error:#}");
        }
    }

    pub fn play_queue(&self, app: &AppWindow, queue: Vec<PlaybackQueueItem>, file_id: u64) {
        let Some(engine) = self.engine.clone() else {
            app.set_player_title("Embedded mpv player is unavailable.".into());
            app.set_view(self.player_view);
            return;
        };

        if queue.is_empty() {
            return;
        }

        {
            let mut prev = self.previous_view.lock().unwrap();
            let current = app.get_view();
            if current != self.player_view {
                *prev = current;
            }
        }

        let index = queue
            .iter()
            .position(|item| item.file_id == file_id)
            .unwrap_or(0);
        set_playlist_model(app, &queue, index);

        {
            let mut state = self.playback_state.lock().unwrap();
            state.queue = queue.clone();
            state.current_index = Some(index);
        }

        start_queue_item(
            app,
            engine,
            self.playback_state.clone(),
            self.client.clone(),
            self.config.clone(),
            self.rt.clone(),
            self.watch_sync.clone(),
            self.metadata_stores.clone(),
            self.player_view,
            queue[index].clone(),
            index,
        );
    }

    fn register_close(&self, app: &AppWindow) {
        let weak = app.as_weak();
        let engine = self.engine.clone();
        let playback_state = self.playback_state.clone();
        let watch_sync = self.watch_sync.clone();
        let settings = self.settings.clone();
        let previous_view = self.previous_view.clone();
        let media_controls = self.media_controls.clone();
        let sleep_inhibitor = self.sleep_inhibitor.clone();
        app.on_player_close(move || {
            let _ = settings.flush();
            {
                let mut state = playback_state.lock().unwrap();
                state.subtitles.reset();
                state.segments.reset();
            }
            CONTEXT_READY.notify_all();
            watch_sync.on_session_end();
            if let Some(engine) = engine.as_ref() {
                if let Err(e) = engine.stop() {
                    warn!("could not stop embedded mpv playback: {e}");
                }
            }
            if let Some(mc) = media_controls.as_ref() {
                mc.lock().unwrap().release();
            }
            sleep_inhibitor.lock().unwrap().release();
            {
                let mut state = playback_state.lock().unwrap();
                state.active = false;
                state.tried_fallback = false;
                state.stream_url = None;
                state.fallback_url = None;
                state.current_scope = None;
                state.start_position = None;
                state.subtitle_meta.clear();
                state.audio_meta.clear();
                state.queue.clear();
                state.current_index = None;
            }
            if let Some(app) = weak.upgrade() {
                segments::reset_ui(&app);
                app.set_player_playlist_current_id("".into());
                set_playlist_nav_state(&app, 0, None);
                app.set_player_playlist_items(ModelRc::from(Rc::new(VecModel::from(Vec::<
                    PlayerPlaylistItem,
                >::new(
                )))));
                let dest = *previous_view.lock().unwrap();
                app.set_view(dest);
                let _ = app
                    .window()
                    .with_winit_window(|w| w.set_cursor_visible(true));
                // The EndFile handler refreshes again once stop() lands; this
                // catches refreshes skipped while the player was in front.
                if WATCH_VIEWS_STALE.swap(false, Ordering::AcqRel) {
                    refresh_watch_state_views(&app);
                }
            }
        });
    }
}

fn build_media_controls(app: &AppWindow, engine: Arc<PlayerEngine>) -> SharedMediaControls {
    let weak = app.as_weak();
    let hwnd = extract_hwnd(app);
    let wrapper = MediaControlsWrapper::new(hwnd, move |cmd| {
        let weak = weak.clone();
        let engine = engine.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            match cmd {
                MediaCommand::Toggle => app.invoke_player_toggle_play(),
                MediaCommand::Play | MediaCommand::Pause => {
                    let paused = matches!(cmd, MediaCommand::Pause);
                    if let Err(e) = engine.set_pause(paused) {
                        warn!("media-key pause change failed: {e}");
                    } else {
                        app.set_player_paused(paused);
                    }
                }
                MediaCommand::Stop => app.invoke_player_close(),
                MediaCommand::Next => app.invoke_player_playlist_next(),
                MediaCommand::Previous => app.invoke_player_playlist_previous(),
                MediaCommand::SeekBy(offset) => {
                    if let Ok(position) = engine.mpv().get_property::<f64>("time-pos") {
                        if let Err(e) = engine.seek(position + offset) {
                            warn!("media-key relative seek failed: {e}");
                        }
                    }
                }
                MediaCommand::Seek(secs) => {
                    if let Err(e) = engine.seek(secs) {
                        warn!("media-key seek failed: {e}");
                    }
                }
            }
        });
    });
    Arc::new(Mutex::new(wrapper))
}

#[cfg(test)]
#[path = "anime4k_smoke.rs"]
mod anime4k_smoke;

#[cfg(test)]
#[path = "enhancements_smoke.rs"]
mod enhancements_smoke;

#[cfg(target_os = "linux")]
fn native_display(app: &AppWindow) -> NativeDisplay {
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    let handle = app.window().window_handle();
    let Ok(display) = handle.display_handle() else {
        return NativeDisplay::None;
    };
    match display.as_raw() {
        RawDisplayHandle::Wayland(h) => NativeDisplay::Wayland(h.display.as_ptr()),
        RawDisplayHandle::Xlib(h) => h
            .display
            .map(|d| NativeDisplay::X11(d.as_ptr()))
            .unwrap_or_default(),
        _ => NativeDisplay::None,
    }
}

#[cfg(not(target_os = "linux"))]
fn native_display(_app: &AppWindow) -> NativeDisplay {
    NativeDisplay::None
}

fn register_renderer(app: &AppWindow, engine: Arc<PlayerEngine>, player_view: i32) {
    let weak = app.as_weak();
    let mut renderer: Option<PlayerRenderer> = None;
    let mut render_failing = false;
    let notifier = app
        .window()
        .set_rendering_notifier(move |state, graphics_api| match state {
            slint::RenderingState::RenderingSetup => {
                #[cfg(target_os = "linux")]
                {
                    super::wayland_inhibitor::mark_surface_ready();
                    let _ = weak.upgrade_in_event_loop(|app| {
                        super::wayland_inhibitor::reconcile(&app);
                    });
                }
                let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api else {
                    warn!("embedded player needs Slint's OpenGL renderer");
                    return;
                };

                let gl = unsafe {
                    glow::Context::from_loader_function_cstr(|name| get_proc_address(name))
                };
                let was_blocked = engine.anime4k_blocked();
                // The native display lets mpv import VA-API surfaces through EGL
                // (zero-copy hwdec) on Linux; it is a no-op elsewhere.
                let display = weak
                    .upgrade()
                    .map(|app| native_display(&app))
                    .unwrap_or_default();
                match PlayerRenderer::with_display(&engine, gl, get_proc_address, display) {
                    Ok(mut player_renderer) => {
                        let redraw_weak = weak.clone();
                        let frame_pending = Arc::new(AtomicBool::new(false));
                        player_renderer.set_update_callback(move || {
                            // Coalesce mpv wakeups: queue at most one UI-thread
                            // task until it has run and requested a redraw.
                            if frame_pending.swap(true, Ordering::AcqRel) {
                                return;
                            }
                            let frame_pending = frame_pending.clone();
                            let _ = redraw_weak.upgrade_in_event_loop(move |app| {
                                frame_pending.store(false, Ordering::Release);
                                if app.get_view() == player_view {
                                    app.window().request_redraw();
                                }
                            });
                        });
                        renderer = Some(player_renderer);
                        if was_blocked || engine.anime4k_blocked() {
                            // Reconcile any remembered shader selection as soon
                            // as the actual graphics capabilities are known.
                            let _ = weak
                                .upgrade_in_event_loop(|app| app.invoke_player_settings_restore());
                        }
                    }
                    Err(e) => warn!("could not create embedded mpv renderer: {e}"),
                }
            }
            slint::RenderingState::BeforeRendering => {
                let (Some(renderer), Some(app)) = (renderer.as_mut(), weak.upgrade()) else {
                    return;
                };
                if app.get_view() != player_view {
                    return;
                }
                let width = app.get_player_texture_width().max(1.0) as u32;
                let height = app.get_player_texture_height().max(1.0) as u32;
                // Only runs mpv (and any shaders) for a new frame or a resize;
                // UI-only repaints reuse the texture Slint already holds.
                match renderer.render_frame(width, height, false) {
                    Ok(image) => {
                        render_failing = false;
                        if let Some(texture) = image {
                            app.set_player_texture(texture);
                        }
                    }
                    Err(e) => {
                        // Retried on the next frame; log once per failure streak.
                        if !std::mem::replace(&mut render_failing, true) {
                            warn!("embedded mpv render failed: {e}");
                        }
                    }
                }
            }
            slint::RenderingState::RenderingTeardown => {
                #[cfg(target_os = "linux")]
                super::wayland_inhibitor::on_surface_teardown();
                // Never let Slint hold the ID of a texture we are about to delete.
                if renderer.is_some() {
                    if let Some(app) = weak.upgrade() {
                        app.set_player_texture(slint::Image::default());
                    }
                }
                renderer = None;
            }
            _ => {}
        });
    if let Err(e) = notifier {
        warn!("embedded player rendering notifier unavailable: {e}");
    }
}

#[allow(clippy::too_many_arguments)]
fn register_events(
    app: &AppWindow,
    engine: Arc<PlayerEngine>,
    playback_state: Arc<Mutex<PlayerPlaybackState>>,
    client: PutioClient,
    config: Arc<ConfigStore>,
    rt: Arc<Runtime>,
    watch_sync: Arc<WatchSyncService>,
    player_view: i32,
    media_controls: Option<SharedMediaControls>,
    sleep_inhibitor: SharedSleepInhibitor,
    segments_service: Arc<crate::segments::Service>,
    metadata_stores: PlaybackMetadataStores,
    track_prefs: Arc<RwLock<TrackPrefsStore>>,
) {
    match engine.create_event_client() {
        Ok(event_client) => {
            if let Err(e) = PlayerEngine::observe_properties(&event_client) {
                warn!("could not observe embedded player properties: {e}");
            }
            let weak = app.as_weak();
            std::thread::spawn(move || {
                let mut throttle = UiThrottle::default();
                let mut last_liveness = Instant::now();
                loop {
                    let event = event_client.wait_event(1.0);
                    let idle = event.is_none();
                    match event {
                        Some(Ok(Event::Shutdown)) => break,
                        Some(Ok(Event::LogMessage {
                            prefix,
                            level,
                            text,
                            ..
                        })) => {
                            if super::anime4k::shader_error(prefix, level, text) {
                                let message = text.to_owned();
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    app.invoke_player_shader_error(message.into());
                                });
                            }
                        }
                        Some(Ok(Event::EndFile(reason))) => {
                            // False while a replacement file is opening: the old
                            // session was already ended by `start_queue_item`.
                            let (current_file, eof_epoch) = {
                                let state = playback_state.lock().unwrap();
                                (state.subtitles.ready, state.subtitles.epoch)
                            };
                            if !current_file {
                                // Ignore stale EndFile events from a superseded item so
                                // they cannot advance or tear down the opening replacement.
                                continue;
                            }
                            if reason == mpv_end_file_reason::Eof {
                                watch_sync.on_eof();
                                let _ = weak.upgrade_in_event_loop(|app| {
                                    refresh_watch_state_views(&app);
                                });
                                let next = {
                                    let state = playback_state.lock().unwrap();
                                    let next_index = state.current_index.map(|idx| idx + 1);
                                    next_index.and_then(|idx| {
                                        state.queue.get(idx).cloned().map(|item| (idx, item))
                                    })
                                };
                                if let Some((idx, item)) = next {
                                    let _ = weak.upgrade_in_event_loop({
                                        let engine = engine.clone();
                                        let playback_state = playback_state.clone();
                                        let client = client.clone();
                                        let config = config.clone();
                                        let rt = rt.clone();
                                        let watch_sync = watch_sync.clone();
                                        let metadata_stores = metadata_stores.clone();
                                        move |app| {
                                            // The player may have been closed, or another
                                            // item picked, since EOF was observed.
                                            {
                                                let state = playback_state.lock().unwrap();
                                                let still_next = state.active
                                                    && state.subtitles.epoch == eof_epoch
                                                    && state.current_index.map(|i| i + 1)
                                                        == Some(idx)
                                                    && state.queue.get(idx).map(|i| i.file_id)
                                                        == Some(item.file_id);
                                                if !still_next {
                                                    return;
                                                }
                                            }
                                            start_queue_item(
                                                &app,
                                                engine,
                                                playback_state,
                                                client,
                                                config,
                                                rt,
                                                watch_sync,
                                                metadata_stores,
                                                player_view,
                                                item,
                                                idx,
                                            );
                                        }
                                    });
                                } else {
                                    subtitles::ended(&playback_state, &weak);
                                    if let Some(mc) = media_controls.clone() {
                                        let _ = weak.upgrade_in_event_loop(move |_| {
                                            mc.lock().unwrap().release()
                                        });
                                    }
                                    sleep_inhibitor.lock().unwrap().release();
                                }
                            } else {
                                watch_sync.on_session_end();
                                let _ = weak.upgrade_in_event_loop(|app| {
                                    refresh_watch_state_views(&app);
                                });
                                subtitles::ended(&playback_state, &weak);
                                if let Some(mc) = media_controls.clone() {
                                    let _ = weak.upgrade_in_event_loop(move |_| {
                                        mc.lock().unwrap().release()
                                    });
                                }
                                sleep_inhibitor.lock().unwrap().release();
                            }
                        }
                        Some(Ok(Event::FileLoaded)) => {
                            let duration = get_f64(&event_client, "duration").unwrap_or(0.0);
                            let path = get_string(&event_client, "path");
                            let (
                                resume,
                                subtitle_epoch,
                                start_track_rev,
                                current_item,
                                current_scope,
                            ) = {
                                let mut state = playback_state.lock().unwrap();
                                // A previous file can finish opening after the queue selection changes.
                                if path.is_none()
                                    || (path != state.subtitles.original_url
                                        && path != state.fallback_url)
                                    || state.current_index.is_none()
                                {
                                    continue;
                                }
                                // Playback starts without waiting for the metadata context,
                                // but remembered tracks need its folder/series scope.
                                if !state.context_ready {
                                    let epoch = state.subtitles.epoch;
                                    state = CONTEXT_READY
                                        .wait_timeout_while(state, CONTEXT_WAIT, |s| {
                                            !s.context_ready && s.subtitles.epoch == epoch
                                        })
                                        .unwrap()
                                        .0;
                                    if state.subtitles.epoch != epoch {
                                        continue;
                                    }
                                }
                                state.active = state.current_index.is_some();
                                state.subtitles.ready = state.active;
                                let current_item = state
                                    .current_index
                                    .and_then(|idx| state.queue.get(idx))
                                    .cloned();
                                let start_position = state.start_position;
                                let resume = current_item
                                    .as_ref()
                                    .and_then(|item| {
                                        watch_sync.start_session(item.file_id, duration)
                                    })
                                    // `loadfile` may already have opened the file there.
                                    .filter(|position| {
                                        start_position
                                            .is_none_or(|start| (start - position).abs() > 2.0)
                                    });
                                let scope = state.current_scope.clone().or_else(|| {
                                    current_item.as_ref().map(|item| TrackScope {
                                        file_id: item.file_id,
                                        ..Default::default()
                                    })
                                });
                                (
                                    resume,
                                    state.subtitles.epoch,
                                    state.track_selection_rev,
                                    current_item,
                                    scope,
                                )
                            };
                            segments::load(
                                &event_client,
                                &weak,
                                &playback_state,
                                &rt,
                                &segments_service,
                            );
                            if let Some(position) = resume {
                                if let Err(e) = engine.seek(position) {
                                    warn!("could not auto-resume playback: {e}");
                                }
                            }
                            let mc_payload: Option<(SharedMediaControls, String, Option<f64>)> =
                                media_controls.as_ref().and_then(|mc| {
                                    let title =
                                        current_item.as_ref().map(|item| item.title.clone())?;
                                    let dur = if duration > 0.0 { Some(duration) } else { None };
                                    Some((mc.clone(), title, dur))
                                });
                            let paused_now =
                                event_client.get_property::<bool>("pause").unwrap_or(false);
                            let position_now = get_f64(&event_client, "time-pos").unwrap_or(0.0);
                            if paused_now {
                                sleep_inhibitor.lock().unwrap().release();
                            } else {
                                sleep_inhibitor.lock().unwrap().acquire();
                            }
                            throttle.reset_for_file();
                            let mut tracks = read_tracks_cached(&event_client, &playback_state);
                            let (audio_match, sub_match) = match current_scope.as_ref() {
                                Some(scope) => {
                                    let prefs = track_prefs.read().unwrap();
                                    (
                                        prefs.resolve_audio(scope, &tracks.audio_meta),
                                        prefs.resolve_subtitle(scope, &tracks.subtitle_meta),
                                    )
                                }
                                None => (TrackMatch::None, TrackMatch::None),
                            };
                            let engine_for_load = engine.clone();
                            let subtitle_state = playback_state.clone();
                            let _ = weak.upgrade_in_event_loop(move |app| {
                            let allow_restore = {
                                let state = subtitle_state.lock().unwrap();
                                if !state.subtitles.ready || state.subtitles.epoch != subtitle_epoch
                                {
                                    return;
                                }
                                state.track_selection_rev == start_track_rev
                            };
                            let mut restored_any = false;
                            if allow_restore {
                                match audio_match {
                                    TrackMatch::Select(id) => {
                                        let id_str = id.to_string();
                                        if tracks.selected_audio.as_str() != id_str {
                                            if let Err(e) = engine_for_load.set_aid(&id_str) {
                                                warn!(
                                                    "could not restore remembered audio track: {e}"
                                                );
                                            } else {
                                                restored_any = true;
                                            }
                                        }
                                    }
                                    TrackMatch::Off => {
                                        if !tracks.selected_audio.is_empty() {
                                            if let Err(e) = engine_for_load.set_aid("") {
                                                warn!("could not disable audio track: {e}");
                                            } else {
                                                restored_any = true;
                                            }
                                        }
                                    }
                                    TrackMatch::None | TrackMatch::LoadExternal { .. } => {}
                                }
                                match sub_match {
                                    TrackMatch::Off => {
                                        if !tracks.selected_subtitle.is_empty() {
                                            if let Err(e) = engine_for_load.set_sid("") {
                                                warn!("could not restore subtitles off: {e}");
                                            } else {
                                                restored_any = true;
                                            }
                                        }
                                    }
                                    TrackMatch::Select(id) => {
                                        let id_str = id.to_string();
                                        if tracks.selected_subtitle.as_str() != id_str {
                                            if let Err(e) = engine_for_load.set_sid(&id_str) {
                                                warn!(
                                                    "could not restore remembered subtitle track: {e}"
                                                );
                                            } else {
                                                restored_any = true;
                                            }
                                        }
                                    }
                                    TrackMatch::LoadExternal { path, title, lang } => {
                                        if let Err(e) =
                                            engine_for_load.add_subtitle(&path, &title, &lang)
                                        {
                                            warn!("could not restore external subtitle: {e}");
                                        } else {
                                            restored_any = true;
                                        }
                                    }
                                    TrackMatch::None => {}
                                }
                            }
                            if restored_any || !allow_restore {
                                tracks = read_tracks_cached(engine_for_load.mpv(), &subtitle_state);
                            }
                            if !tracks.selected_subtitle.is_empty() {
                                let mut state = subtitle_state.lock().unwrap();
                                if state.subtitles.ready && state.subtitles.epoch == subtitle_epoch
                                {
                                    state.last_subtitle_track =
                                        Some(tracks.selected_subtitle.clone());
                                }
                            }
                            if let Some((mc, title, dur)) = mc_payload {
                                let hwnd = extract_hwnd(&app);
                                let mut guard = mc.lock().unwrap();
                                guard.update_hwnd(hwnd);
                                guard.ensure_active(&title, dur, paused_now, position_now);
                            }
                            app.invoke_player_settings_restore();
                            app.set_player_subtitle_search_available(true);
                            apply_tracks(&app, tracks);
                        });
                        }
                        Some(Ok(Event::AudioReconfig)) => {
                            let tracks = read_tracks_cached(&event_client, &playback_state);
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                apply_tracks(&app, tracks);
                            });
                        }
                        Some(Ok(Event::Seek)) => {
                            // The held-back position predates the seek.
                            throttle.pending_position = None;
                            throttle.force_position = true;
                            if playback_state.lock().unwrap().subtitles.ready {
                                watch_sync.on_seek();
                            }
                            if let Some(mc) = media_controls.clone() {
                                let position = get_f64(&event_client, "time-pos").unwrap_or(0.0);
                                let _ = weak.upgrade_in_event_loop(move |_| {
                                    let mut mc = mc.lock().unwrap();
                                    mc.set_position(position);
                                    mc.flush_position();
                                });
                            }
                        }
                        Some(Ok(Event::PropertyChange { name, change, .. })) => {
                            if name == "duration" {
                                segments::load(
                                    &event_client,
                                    &weak,
                                    &playback_state,
                                    &rt,
                                    &segments_service,
                                );
                            }
                            if name == "time-pos" {
                                if let PropertyData::Double(position) = change {
                                    if throttle.duration > 30.0
                                        && (throttle.duration - position)
                                            <= PREFETCH_BEFORE_END_SECS
                                    {
                                        maybe_prefetch_next_url(
                                            &playback_state,
                                            &client,
                                            &config,
                                            &rt,
                                        );
                                    }
                                }
                            }
                            if name == "track-list/count" || name == "sid" {
                                let tracks = read_tracks_cached(&event_client, &playback_state);
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    apply_tracks(&app, tracks);
                                });
                            } else {
                                apply_property_change(
                                    &weak,
                                    &watch_sync,
                                    media_controls.as_ref(),
                                    &sleep_inhibitor,
                                    &playback_state,
                                    &mut throttle,
                                    name,
                                    change,
                                );
                            }
                        }
                        Some(Ok(_)) | None => {}
                        // Only mpv error codes mean the file failed; undecodable text
                        // (e.g. invalid UTF-8 subtitle lines) must not end playback.
                        Some(Err(e @ libmpv2::Error::Raw(_))) => {
                            handle_playback_error(
                                &weak,
                                &engine,
                                &playback_state,
                                &watch_sync,
                                media_controls.as_ref(),
                                &sleep_inhibitor,
                                e.to_string(),
                            );
                        }
                        Some(Err(e)) => tracing::debug!("ignoring undecodable mpv event: {e}"),
                    }

                    if let Some((position, label)) = throttle.due_pending_position() {
                        post_position(&weak, media_controls.as_ref(), position, label);
                    }

                    // Probe the UI event loop when idle or once a second instead of
                    // queuing a no-op UI task for every mpv event.
                    if idle || last_liveness.elapsed() >= LIVENESS_INTERVAL {
                        last_liveness = Instant::now();
                        if weak.upgrade_in_event_loop(|_| {}).is_err() {
                            break;
                        }
                    }
                }
            });
        }
        Err(e) => warn!("could not create embedded mpv event client: {e}"),
    }
}

const LIVENESS_INTERVAL: Duration = Duration::from_secs(1);
const POSITION_UI_INTERVAL: Duration = Duration::from_millis(200);
const CACHE_UI_INTERVAL: Duration = Duration::from_millis(500);

/// Event-thread state that rate-limits high-frequency property updates
/// (`time-pos` fires every video frame) before they reach the UI thread.
#[derive(Default)]
struct UiThrottle {
    last_position_post: Option<Instant>,
    last_position_second: Option<u64>,
    /// Post the next position immediately (after a seek, pause or file load).
    force_position: bool,
    /// Latest position held back by the rate limit (trailing-edge flush).
    pending_position: Option<f64>,
    duration: f64,
    last_cache_post: Option<Instant>,
    last_cache_fraction: f32,
}

impl UiThrottle {
    /// `start_queue_item` reset the UI to 0:00 / no buffer for the new file.
    fn reset_for_file(&mut self) {
        self.force_position = true;
        self.pending_position = None;
        self.last_position_second = None;
        self.last_cache_post = None;
        self.last_cache_fraction = 0.0;
    }

    /// Whether to post `position` now, and its label if the second changed.
    fn position(&mut self, position: f64) -> Option<Option<String>> {
        let now = Instant::now();
        let due = std::mem::take(&mut self.force_position)
            || self
                .last_position_post
                .is_none_or(|last| now.duration_since(last) >= POSITION_UI_INTERVAL);
        if !due {
            self.pending_position = Some(position);
            return None;
        }
        self.pending_position = None;
        self.last_position_post = Some(now);
        let second = if position.is_finite() && position > 0.0 {
            position.round() as u64
        } else {
            0
        };
        let label = (self.last_position_second != Some(second)).then(|| {
            self.last_position_second = Some(second);
            format_time(position)
        });
        Some(label)
    }

    /// A held-back position whose rate-limit window has passed, so the UI
    /// settles on the true final position when updates stop (pause, stall).
    fn due_pending_position(&mut self) -> Option<(f64, Option<String>)> {
        let position = self.pending_position?;
        let elapsed = self
            .last_position_post
            .is_none_or(|last| last.elapsed() >= POSITION_UI_INTERVAL);
        if !elapsed {
            return None;
        }
        self.force_position = true;
        self.position(position).map(|label| (position, label))
    }

    fn cache_fraction(&mut self, cache_time: f64) -> Option<f32> {
        let fraction = if self.duration > 0.0 && cache_time.is_finite() {
            (cache_time / self.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let now = Instant::now();
        let changed = (fraction - self.last_cache_fraction).abs() >= 0.001
            || (fraction >= 1.0) != (self.last_cache_fraction >= 1.0);
        let due = self
            .last_cache_post
            .is_none_or(|last| now.duration_since(last) >= CACHE_UI_INTERVAL);
        if !changed || !due {
            return None;
        }
        self.last_cache_post = Some(now);
        self.last_cache_fraction = fraction;
        Some(fraction)
    }
}

fn post_position(
    weak: &slint::Weak<AppWindow>,
    media_controls: Option<&SharedMediaControls>,
    position: f64,
    label: Option<String>,
) {
    let media_controls = media_controls.cloned();
    let _ = weak.upgrade_in_event_loop(move |app| {
        if let Some(mc) = media_controls {
            mc.lock().unwrap().set_position(position);
        }
        app.set_player_position(position as f32);
        if let Some(label) = label {
            app.set_player_position_label(label.into());
        }
    });
}

/// An mpv playback error: retry once with the MP4 fallback stream, otherwise
/// end the session fully so nothing (sleep inhibition, media controls, watch
/// session) is left behind for a file that never played.
fn handle_playback_error(
    weak: &slint::Weak<AppWindow>,
    engine: &PlayerEngine,
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    watch_sync: &WatchSyncService,
    media_controls: Option<&SharedMediaControls>,
    sleep_inhibitor: &SharedSleepInhibitor,
    error_message: String,
) {
    enum Recovery {
        Ignore,
        Fallback(String, Option<f64>),
        Teardown,
    }
    let recovery = {
        let mut state = playback_state.lock().unwrap();
        if !state.active {
            Recovery::Ignore
        } else if let Some(url) = state.stream_url.take() {
            // The downloaded copy does not play, so stream the file after all.
            state.segments.reset();
            state.subtitles.original_url = Some(url.clone());
            Recovery::Fallback(url, state.start_position)
        } else if !state.tried_fallback && state.fallback_url.is_some() {
            state.tried_fallback = true;
            state.segments.reset();
            let url = state.fallback_url.clone().unwrap_or_default();
            Recovery::Fallback(url, state.start_position)
        } else {
            Recovery::Teardown
        }
    };

    let teardown = |message: String| {
        warn!("embedded mpv playback failed: {message}");
        watch_sync.on_session_end();
        // Resets subtitle/segment sessions when the file had loaded.
        subtitles::ended(playback_state, weak);
        playback_state.lock().unwrap().active = false;
        sleep_inhibitor.lock().unwrap().release();
        let media_controls = media_controls.cloned();
        let _ = weak.upgrade_in_event_loop(move |app| {
            if let Some(mc) = media_controls {
                mc.lock().unwrap().release();
            }
            subtitles::reset_ui(&app);
            segments::reset_ui(&app);
            app.set_player_title(format!("Embedded playback failed: {message}").into());
            refresh_watch_state_views(&app);
        });
    };

    match recovery {
        Recovery::Ignore => {}
        Recovery::Fallback(url, start) => {
            let _ = weak.upgrade_in_event_loop(|app| segments::reset_ui(&app));
            warn!("embedded mpv original playback failed, trying fallback: {error_message}");
            if let Err(load_err) = engine.load_at(&url, start) {
                teardown(load_err.to_string());
            }
        }
        Recovery::Teardown => teardown(error_message),
    }
}

#[allow(clippy::too_many_arguments)]
fn register_callbacks(
    app: &AppWindow,
    engine: Arc<PlayerEngine>,
    playback_state: Arc<Mutex<PlayerPlaybackState>>,
    client: PutioClient,
    config: Arc<ConfigStore>,
    rt: Arc<Runtime>,
    watch_sync: Arc<WatchSyncService>,
    track_prefs: Arc<RwLock<TrackPrefsStore>>,
    metadata_stores: PlaybackMetadataStores,
    player_view: i32,
) {
    segments::register(
        app,
        engine.clone(),
        playback_state.clone(),
        watch_sync.clone(),
    );
    subtitles::register(
        app,
        engine.clone(),
        playback_state.clone(),
        client.clone(),
        config.clone(),
        rt.clone(),
        track_prefs.clone(),
    );
    let weak = app.as_weak();
    let engine_for_play = engine.clone();
    app.on_player_toggle_play(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let paused = !app.get_player_paused();
        app.set_player_paused(paused);
        if let Err(e) = engine_for_play.set_pause(paused) {
            warn!("could not toggle embedded mpv playback: {e}");
        }
    });

    let weak = app.as_weak();
    let engine_for_step = engine.clone();
    app.on_player_frame_step(move |backward| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        match engine_for_step.frame_step(backward) {
            Ok(()) => app.set_player_paused(true),
            Err(e) => warn!("could not step embedded mpv by a frame: {e}"),
        }
    });

    let seeker = SeekCoalescer::new(engine.clone(), playback_state.clone());
    app.on_player_seek(move |seconds| seeker.seek(seconds.into()));

    let weak = app.as_weak();
    let engine_for_volume = engine.clone();
    app.on_player_set_volume(move |volume| {
        if let Some(app) = weak.upgrade() {
            app.set_player_volume(volume);
            if volume > 0.0 && app.get_player_muted() {
                app.set_player_muted(false);
                let _ = engine_for_volume.set_mute(false);
            }
        }
        if let Err(e) = engine_for_volume.set_volume(volume.into()) {
            warn!("could not set embedded mpv volume: {e}");
        }
    });

    let weak = app.as_weak();
    let engine_for_mute = engine.clone();
    app.on_player_toggle_mute(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let muted = !app.get_player_muted();
        app.set_player_muted(muted);
        if let Err(e) = engine_for_mute.set_mute(muted) {
            warn!("could not toggle embedded mpv mute: {e}");
        }
    });

    let weak = app.as_weak();
    let engine_for_subtitle = engine.clone();
    let subtitle_state = playback_state.clone();
    let subtitle_prefs = track_prefs.clone();
    app.on_player_select_subtitle(move |track_id| {
        subtitles::cancel_download(&subtitle_state, &weak);
        {
            let mut state = subtitle_state.lock().unwrap();
            if !state.subtitles.ready {
                return;
            }
            state.track_selection_rev = state.track_selection_rev.wrapping_add(1);
            if !track_id.is_empty() {
                state.last_subtitle_track = Some(track_id.clone());
            }
        }
        match engine_for_subtitle.set_sid(track_id.as_str()) {
            Ok(()) => record_subtitle_selection(
                &subtitle_state,
                &subtitle_prefs,
                &engine_for_subtitle,
                track_id.as_str(),
            ),
            Err(e) => warn!("could not select embedded mpv subtitle track: {e}"),
        }
        if let Some(app) = weak.upgrade() {
            if let Err(e) =
                engine_for_subtitle.set_sub_visibility(app.get_player_subtitle_render_mode() == 0)
            {
                warn!("could not update embedded mpv subtitle visibility: {e}");
            }
        }
    });

    let weak = app.as_weak();
    let engine_for_captions = engine.clone();
    let captions_state = playback_state.clone();
    let captions_prefs = track_prefs.clone();
    app.on_player_toggle_captions(move || {
        subtitles::cancel_download(&captions_state, &weak);
        let Some(app) = weak.upgrade() else {
            return;
        };

        let current = app.get_player_selected_subtitle();
        let next = {
            let mut state = captions_state.lock().unwrap();
            if !state.subtitles.ready {
                return;
            }
            let next = if current.is_empty() {
                state
                    .last_subtitle_track
                    .clone()
                    .or_else(|| first_available_subtitle(&app))
                    .unwrap_or_default()
            } else {
                state.last_subtitle_track = Some(current.clone());
                SharedString::from("")
            };
            if current.is_empty() && next.is_empty() {
                return;
            }
            state.track_selection_rev = state.track_selection_rev.wrapping_add(1);
            next
        };

        app.set_player_selected_subtitle(next.clone());
        match engine_for_captions.set_sid(next.as_str()) {
            Ok(()) => record_subtitle_selection(
                &captions_state,
                &captions_prefs,
                &engine_for_captions,
                next.as_str(),
            ),
            Err(e) => warn!("could not toggle embedded mpv captions: {e}"),
        }
        if let Err(e) =
            engine_for_captions.set_sub_visibility(app.get_player_subtitle_render_mode() == 0)
        {
            warn!("could not update embedded mpv subtitle visibility: {e}");
        }
    });

    let weak = app.as_weak();
    let engine_for_subtitle_mode = engine.clone();
    app.on_player_subtitle_render_mode_changed(move |mode| {
        let mode = mode.clamp(0, 1);
        if let Some(app) = weak.upgrade() {
            app.set_player_subtitle_render_mode(mode);
        }
        if let Err(e) = engine_for_subtitle_mode.set_sub_visibility(mode == 0) {
            warn!("could not switch embedded mpv subtitle rendering mode: {e}");
        }
    });

    let engine_for_audio = engine.clone();
    let audio_state = playback_state.clone();
    let audio_prefs = track_prefs;
    app.on_player_select_audio(move |track_id| {
        {
            let mut state = audio_state.lock().unwrap();
            if !state.subtitles.ready {
                return;
            }
            state.track_selection_rev = state.track_selection_rev.wrapping_add(1);
        }
        match engine_for_audio.set_aid(track_id.as_str()) {
            Ok(()) => record_audio_selection(
                &audio_state,
                &audio_prefs,
                &engine_for_audio,
                track_id.as_str(),
            ),
            Err(e) => warn!("could not select embedded mpv audio track: {e}"),
        }
    });

    let weak = app.as_weak();
    let engine_for_playlist = engine.clone();
    let playlist_state = playback_state.clone();
    let play_client = client.clone();
    let play_config = config.clone();
    let play_rt = rt.clone();
    let play_watch_sync = watch_sync.clone();
    let play_metadata_stores = metadata_stores.clone();
    app.on_player_playlist_play(move |file_id| {
        let Ok(file_id) = file_id.as_str().parse::<u64>() else {
            return;
        };
        let Some(app) = weak.upgrade() else {
            return;
        };
        let item = {
            let state = playlist_state.lock().unwrap();
            state
                .queue
                .iter()
                .enumerate()
                .find(|(_, item)| item.file_id == file_id)
                .map(|(idx, item)| (idx, item.clone()))
        };
        if let Some((idx, item)) = item {
            start_queue_item(
                &app,
                engine_for_playlist.clone(),
                playlist_state.clone(),
                play_client.clone(),
                play_config.clone(),
                play_rt.clone(),
                play_watch_sync.clone(),
                play_metadata_stores.clone(),
                player_view,
                item,
                idx,
            );
        }
    });

    let weak = app.as_weak();
    let engine_for_playlist_previous = engine.clone();
    let previous_state = playback_state.clone();
    let previous_client = client.clone();
    let previous_config = config.clone();
    let previous_rt = rt.clone();
    let previous_watch_sync = watch_sync.clone();
    let previous_metadata_stores = metadata_stores.clone();
    app.on_player_playlist_previous(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let item = adjacent_queue_item(&previous_state, -1);
        if let Some((idx, item)) = item {
            start_queue_item(
                &app,
                engine_for_playlist_previous.clone(),
                previous_state.clone(),
                previous_client.clone(),
                previous_config.clone(),
                previous_rt.clone(),
                previous_watch_sync.clone(),
                previous_metadata_stores.clone(),
                player_view,
                item,
                idx,
            );
        }
    });

    let weak = app.as_weak();
    let engine_for_playlist_next = engine.clone();
    let next_state = playback_state.clone();
    app.on_player_playlist_next(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let item = adjacent_queue_item(&next_state, 1);
        if let Some((idx, item)) = item {
            start_queue_item(
                &app,
                engine_for_playlist_next.clone(),
                next_state.clone(),
                client.clone(),
                config.clone(),
                rt.clone(),
                watch_sync.clone(),
                metadata_stores.clone(),
                player_view,
                item,
                idx,
            );
        }
    });

    let weak = app.as_weak();
    app.on_player_toggle_fullscreen(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let fullscreen = !app.get_player_fullscreen();
        app.set_player_fullscreen(fullscreen);
        app.window().set_fullscreen(fullscreen);
    });

    let weak = app.as_weak();
    app.on_player_exit_fullscreen(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        if app.get_player_fullscreen() {
            app.set_player_fullscreen(false);
            app.window().set_fullscreen(false);
        }
    });

    let weak = app.as_weak();
    app.on_player_cursor_hidden_changed(move |hide| {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let _ = app.window().with_winit_window(|w| {
            w.set_cursor_visible(!hide);
        });
    });
}

fn current_track_scope(playback_state: &Arc<Mutex<PlayerPlaybackState>>) -> Option<TrackScope> {
    let state = playback_state.lock().unwrap();
    if !state.subtitles.ready {
        return None;
    }
    state.current_scope.clone().or_else(|| {
        state
            .current_index
            .and_then(|idx| state.queue.get(idx))
            .map(|item| TrackScope {
                file_id: item.file_id,
                ..Default::default()
            })
    })
}

fn record_subtitle_selection(
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    track_prefs: &Arc<RwLock<TrackPrefsStore>>,
    engine: &PlayerEngine,
    track_id: &str,
) {
    let Some(scope) = current_track_scope(playback_state) else {
        return;
    };
    let choice = if track_id.is_empty() {
        TrackChoice::Off
    } else {
        let Ok(id) = track_id.parse::<i64>() else {
            return;
        };
        let Some(meta) = cached_track_meta(playback_state, engine, id, false) else {
            return;
        };
        meta.to_choice()
    };
    if let Err(e) = track_prefs.write().unwrap().record_subtitle(&scope, choice) {
        warn!("could not save subtitle track preference: {e}");
    }
}

fn record_audio_selection(
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    track_prefs: &Arc<RwLock<TrackPrefsStore>>,
    engine: &PlayerEngine,
    track_id: &str,
) {
    let Ok(id) = track_id.parse::<i64>() else {
        return;
    };
    let Some(scope) = current_track_scope(playback_state) else {
        return;
    };
    let Some(meta) = cached_track_meta(playback_state, engine, id, true) else {
        return;
    };
    if let Err(e) = track_prefs
        .write()
        .unwrap()
        .record_audio(&scope, meta.to_choice())
    {
        warn!("could not save audio track preference: {e}");
    }
}

/// Track metadata for `id` from the cached `track-list`, re-reading mpv only if
/// the track is unknown (e.g. it was added since the last read).
fn cached_track_meta(
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    engine: &PlayerEngine,
    id: i64,
    audio: bool,
) -> Option<TrackMetadata> {
    let find = |state: &PlayerPlaybackState| {
        let list = if audio {
            &state.audio_meta
        } else {
            &state.subtitle_meta
        };
        list.iter().find(|m| m.id == id).cloned()
    };
    if let Some(meta) = find(&playback_state.lock().unwrap()) {
        return Some(meta);
    }
    read_tracks_cached(engine.mpv(), playback_state);
    find(&playback_state.lock().unwrap())
}

const SCRUB_BURST: Duration = Duration::from_millis(400);
const SCRUB_SETTLE: Duration = Duration::from_millis(250);

/// Seeks from the UI. Isolated seeks (clicks, arrow keys) are exact. Rapid
/// seeks while the user drags the progress bar use fast keyframe seeks, and a
/// trailing exact seek lands on the final position once the drag settles.
struct SeekCoalescer {
    engine: Arc<PlayerEngine>,
    playback_state: Arc<Mutex<PlayerPlaybackState>>,
    state: Rc<RefCell<SeekCoalescerState>>,
    settle: Rc<slint::Timer>,
}

#[derive(Default)]
struct SeekCoalescerState {
    last_seek: Option<Instant>,
    pending_exact: Option<(u64, f64)>,
}

impl SeekCoalescer {
    fn new(engine: Arc<PlayerEngine>, playback_state: Arc<Mutex<PlayerPlaybackState>>) -> Self {
        Self {
            engine,
            playback_state,
            state: Rc::default(),
            settle: Rc::new(slint::Timer::default()),
        }
    }

    fn seek(&self, seconds: f64) {
        let now = Instant::now();
        let epoch = self.playback_state.lock().unwrap().subtitles.epoch;
        let burst = {
            let mut state = self.state.borrow_mut();
            let burst = state
                .last_seek
                .is_some_and(|last| now.duration_since(last) < SCRUB_BURST);
            state.last_seek = Some(now);
            state.pending_exact = burst.then_some((epoch, seconds));
            burst
        };
        let result = if burst {
            self.engine.seek_keyframe(seconds)
        } else {
            self.settle.stop();
            self.engine.seek(seconds)
        };
        if let Err(e) = result {
            warn!("could not seek embedded mpv playback: {e}");
            return;
        }
        if burst {
            let engine = self.engine.clone();
            let playback_state = self.playback_state.clone();
            let state = self.state.clone();
            self.settle
                .start(slint::TimerMode::SingleShot, SCRUB_SETTLE, move || {
                    let Some((seek_epoch, position)) = state.borrow_mut().pending_exact.take()
                    else {
                        return;
                    };
                    if playback_state.lock().unwrap().subtitles.epoch != seek_epoch {
                        return;
                    }
                    if let Err(e) = engine.seek(position) {
                        warn!("could not finish embedded mpv seek: {e}");
                    }
                });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_queue_item(
    app: &AppWindow,
    engine: Arc<PlayerEngine>,
    playback_state: Arc<Mutex<PlayerPlaybackState>>,
    client: PutioClient,
    config: Arc<ConfigStore>,
    rt: Arc<Runtime>,
    watch_sync: Arc<WatchSyncService>,
    metadata_stores: PlaybackMetadataStores,
    player_view: i32,
    item: PlaybackQueueItem,
    index: usize,
) {
    let token = config.oauth_token();
    // A downloaded copy does not need put.io.
    if token.is_empty() && metadata_stores.library.known_copy(item.file_id).is_none() {
        app.set_player_title("Sign in before playing media.".into());
        app.set_view(player_view);
        return;
    }

    let fallback_url = putio::stream::fallback_mp4_stream_url(&token, item.file_id);
    let stream_url = putio::stream::original_stream_url(&token, item.file_id);
    watch_sync.on_session_end();
    {
        let mut state = playback_state.lock().unwrap();
        state.subtitles.reset();
        state.segments.reset();
        state.active = true;
        state.tried_fallback = false;
        state.stream_url = None;
        state.fallback_url = Some(fallback_url.clone());
        state.last_subtitle_track = None;
        state.current_scope = None;
        state.context_ready = false;
        state.start_position = None;
        state.subtitle_meta.clear();
        state.audio_meta.clear();
        state.track_selection_rev = state.track_selection_rev.wrapping_add(1);
        state.current_index = Some(index);
        state.prefetch_started_for = None;
    }
    CONTEXT_READY.notify_all();

    let prefetched_url = {
        let mut state = playback_state.lock().unwrap();
        match state.prefetched_url.take() {
            Some((cached_id, cached_token, url, fetched_at))
                if cached_id == item.file_id
                    && cached_token == token
                    && fetched_at.elapsed() < PREFETCH_URL_TTL =>
            {
                Some(url)
            }
            _ => None,
        }
    };

    app.set_player_playlist_current_id(item.file_id.to_string().into());
    let queue_len = playback_state.lock().unwrap().queue.len();
    set_playlist_nav_state(app, queue_len, Some(index));
    app.set_player_title(format!("Opening {}...", item.title).into());
    reset_player_state(app);
    if let Err(e) = engine.set_sub_visibility(true) {
        warn!("could not reset embedded mpv subtitle visibility: {e}");
    }
    app.set_view(player_view);

    let weak = app.as_weak();
    let playback_title = item.title.clone();
    let file_id = item.file_id;
    let item_for_ctx = item;
    let epoch = playback_state.lock().unwrap().subtitles.epoch;
    let ctx_state = playback_state.clone();
    rt.spawn(async move {
        // Local metadata lookups run alongside stream resolution, but never
        // delay opening the stream; FileLoaded waits for them if needed.
        let context_stores = metadata_stores.clone();
        let context = tokio::task::spawn_blocking(move || {
            context::resolve_item_context(&item_for_ctx, &context_stores)
        });
        let pull_sync = watch_sync.clone();
        let initial_pull = tokio::task::spawn_blocking(move || {
            pull_sync.wait_for_initial_pull(INITIAL_PULL_PLAYBACK_WAIT);
        });
        let resolve = async {
            match prefetched_url {
                Some(url) => Ok(url),
                None => putio::stream::resolve_play_url(&client, &token, file_id).await,
            }
        };
        let (local, resolved) = match find_local_copy(&metadata_stores, file_id).await {
            LocalCopy::Found(path) => (Some(path), None),
            LocalCopy::Missing => (None, Some(resolve.await)),
            LocalCopy::Maybe(wanted, candidates) => {
                let resolved = resolve.await;
                let url = resolved.as_deref().ok();
                let found = metadata_stores
                    .library
                    .confirm(&wanted, candidates, url)
                    .await;
                (found, Some(resolved))
            }
        };
        let local = local.and_then(|path| path.to_str().map(str::to_owned));
        let _ = initial_pull.await;
        let _ = weak.upgrade_in_event_loop(move |app| {
            let mut state = playback_state.lock().unwrap();
            if state.subtitles.epoch != epoch {
                return;
            }
            let original = match local {
                Some(path) => {
                    state.stream_url = Some(stream_url);
                    Some(path)
                }
                None => resolved.and_then(Result::ok),
            };
            state.subtitles.original_url = original.clone();
            let url = original.unwrap_or_else(|| fallback_url.clone());
            // Already on the fallback stream: a playback error must not retry it.
            if url == fallback_url {
                state.tried_fallback = true;
            }
            // Resume inside `loadfile` so mpv opens and buffers the stream at the
            // saved position instead of at 0 followed by a seek. Read-only lookup
            // here; `Event::FileLoaded` starts the actual `WatchSession`.
            let start = watch_sync.resume_position(file_id, 0.0);
            let message = match engine.load_at(&url, start) {
                Ok(applied) => {
                    state.start_position = start.filter(|_| applied);
                    // A deliberate Play/Next action starts the selected episode even if
                    // the previous episode was paused when its credits were skipped.
                    if let Err(e) = engine.set_pause(false) {
                        warn!("could not start selected episode: {e}");
                    }
                    playback_title
                }
                Err(_) => {
                    state.active = false;
                    "Could not start embedded playback.".to_string()
                }
            };
            drop(state);
            app.set_player_title(message.into());
            app.window().request_redraw();
        });
        let context = context.await;
        let mut state = ctx_state.lock().unwrap();
        if state.subtitles.epoch != epoch {
            drop(state);
            CONTEXT_READY.notify_all();
            return;
        }
        if let Ok(ctx) = context {
            state.current_scope = Some(ctx.scope);
            state.subtitles.context = ctx.search;
        }
        state.context_ready = true;
        drop(state);
        CONTEXT_READY.notify_all();
    });
}

enum LocalCopy {
    Found(std::path::PathBuf),
    Maybe(Wanted, Vec<std::path::PathBuf>),
    Missing,
}

/// Look for a downloaded copy without waiting for the network, or for long.
async fn find_local_copy(stores: &PlaybackMetadataStores, file_id: u64) -> LocalCopy {
    let stores = stores.clone();
    let lookup = tokio::task::spawn_blocking(move || {
        let Some((file, folders)) = stores.files.find_file(file_id) else {
            // Deleted from put.io, but the downloaded copy stays.
            return match stores.library.known_copy(file_id) {
                Some(path) => LocalCopy::Found(path),
                None => LocalCopy::Missing,
            };
        };
        let wanted = Wanted::new(&file, &folders);
        match stores.library.lookup(&wanted) {
            Lookup::Found(path) => LocalCopy::Found(path),
            Lookup::Maybe(candidates) => LocalCopy::Maybe(wanted, candidates),
            Lookup::Missing => LocalCopy::Missing,
        }
    });
    match tokio::time::timeout(LOCAL_LOOKUP_WAIT, lookup).await {
        Ok(Ok(found)) => found,
        // A sleeping or unreachable drive must not hold up streaming.
        _ => LocalCopy::Missing,
    }
}

fn maybe_prefetch_next_url(
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    client: &PutioClient,
    config: &ConfigStore,
    rt: &Runtime,
) {
    let next_file_id = {
        let mut state = playback_state.lock().unwrap();
        if !state.active || !state.subtitles.ready {
            return;
        }
        let Some(next_id) = state
            .current_index
            .and_then(|idx| state.queue.get(idx + 1))
            .map(|item| item.file_id)
        else {
            return;
        };
        if state.prefetch_started_for == Some(next_id) {
            return;
        }
        state.prefetch_started_for = Some(next_id);
        next_id
    };

    let token = config.oauth_token();
    if token.is_empty() {
        return;
    }
    let client = client.clone();
    let playback_state = playback_state.clone();
    rt.spawn(async move {
        if let Ok(url) = putio::stream::resolve_play_url(&client, &token, next_file_id).await {
            let mut state = playback_state.lock().unwrap();
            if state.prefetch_started_for == Some(next_file_id) {
                state.prefetched_url = Some((next_file_id, token, url, Instant::now()));
            }
        }
    });
}

fn set_playlist_model(app: &AppWindow, queue: &[PlaybackQueueItem], current_index: usize) {
    let rows = queue
        .iter()
        .map(|item| PlayerPlaylistItem {
            file_id: item.file_id.to_string().into(),
            title: item.title.as_str().into(),
            meta: item.meta.as_str().into(),
        })
        .collect::<Vec<_>>();
    app.set_player_playlist_items(ModelRc::from(Rc::new(VecModel::from(rows))));
    if let Some(current) = queue.get(current_index) {
        app.set_player_playlist_current_id(current.file_id.to_string().into());
    }
    set_playlist_nav_state(app, queue.len(), Some(current_index));
}

fn set_playlist_nav_state(app: &AppWindow, queue_len: usize, current_index: Option<usize>) {
    let has_previous = current_index.is_some_and(|idx| idx > 0 && idx < queue_len);
    let has_next = current_index.is_some_and(|idx| idx + 1 < queue_len);
    app.set_player_playlist_has_previous(has_previous);
    app.set_player_playlist_has_next(has_next);
}

fn adjacent_queue_item(
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    offset: isize,
) -> Option<(usize, PlaybackQueueItem)> {
    let state = playback_state.lock().unwrap();
    let current = state.current_index?;
    let next = current.checked_add_signed(offset)?;
    state.queue.get(next).cloned().map(|item| (next, item))
}

fn reset_player_state(app: &AppWindow) {
    app.set_player_bitmap_subtitles(false);
    subtitles::reset_ui(app);
    segments::reset_ui(app);
    app.set_player_paused(false);
    app.set_player_position(0.0);
    app.set_player_buffered_fraction(0.0);
    app.set_player_position_label("0:00".into());
    app.set_player_duration(0.0);
    app.set_player_duration_label("0:00".into());
    app.set_player_subtitle_text("".into());
    app.set_player_subtitle_render_mode(0);
    app.set_player_selected_subtitle("".into());
    app.set_player_selected_audio("".into());
    app.set_player_subtitle_tracks(ModelRc::from(Rc::new(VecModel::from(
        Vec::<PlayerTrack>::new(),
    ))));
    app.set_player_audio_tracks(ModelRc::from(Rc::new(VecModel::from(
        Vec::<PlayerTrack>::new(),
    ))));
}

pub(crate) fn refresh_watch_state_views(app: &AppWindow) {
    // Rebuilding hidden library views during playback costs UI-thread time
    // for nothing; refresh them when the player closes instead.
    if app.get_view() == crate::app_ui::VIEW_PLAYER {
        WATCH_VIEWS_STALE.store(true, Ordering::Release);
        return;
    }
    WATCH_VIEWS_STALE.store(false, Ordering::Release);
    app.invoke_request_refresh();
    app.invoke_media_refresh();
    if app.get_tv_show_series_id() != 0 {
        app.invoke_tv_show_season_changed(app.get_tv_show_season_idx());
    }
    app.invoke_settings_refresh();
}

fn first_available_subtitle(app: &AppWindow) -> Option<SharedString> {
    let tracks = app.get_player_subtitle_tracks();
    for index in 0..tracks.row_count() {
        let Some(track) = tracks.row_data(index) else {
            continue;
        };
        if !track.id.is_empty() {
            return Some(track.id);
        }
    }
    None
}

#[derive(Debug)]
struct PlayerTracks {
    subtitles: Vec<PlayerTrack>,
    subtitle_meta: Vec<TrackMetadata>,
    selected_subtitle: SharedString,
    bitmap_subtitles: bool,
    audio: Vec<PlayerTrack>,
    audio_meta: Vec<TrackMetadata>,
    selected_audio: SharedString,
}

#[allow(clippy::too_many_arguments)]
fn apply_property_change(
    weak: &slint::Weak<AppWindow>,
    watch_sync: &WatchSyncService,
    media_controls: Option<&SharedMediaControls>,
    sleep_inhibitor: &SharedSleepInhibitor,
    playback_state: &Arc<Mutex<PlayerPlaybackState>>,
    throttle: &mut UiThrottle,
    name: &str,
    change: PropertyData<'_>,
) {
    match (name, change) {
        ("pause", PropertyData::Flag(paused)) => {
            throttle.force_position = true;
            watch_sync.on_pause(paused);
            let media_controls = media_controls.cloned();
            if playback_state.lock().unwrap().active {
                if paused {
                    sleep_inhibitor.lock().unwrap().release();
                } else {
                    sleep_inhibitor.lock().unwrap().acquire();
                }
            }
            let _ = weak.upgrade_in_event_loop(move |app| {
                if let Some(mc) = media_controls {
                    mc.lock().unwrap().set_paused(paused);
                }
                app.set_player_paused(paused);
            });
        }
        ("time-pos", PropertyData::Double(position)) => {
            // Positions reported while a replacement file opens belong to the
            // previous file and must not be recorded against the new one.
            if playback_state.lock().unwrap().subtitles.ready {
                watch_sync.on_position(position, 0.0);
            }
            segments::position(weak, playback_state, position);
            // time-pos fires every frame; the UI only needs ~5 Hz and a new
            // label once per second.
            if let Some(label) = throttle.position(position) {
                post_position(weak, media_controls, position, label);
            }
        }
        ("duration", PropertyData::Double(duration)) => {
            throttle.duration = duration;
            watch_sync.on_duration(duration);
            let media_controls = media_controls.cloned();
            let label = format_time(duration);
            let _ = weak.upgrade_in_event_loop(move |app| {
                if let Some(mc) = media_controls {
                    mc.lock()
                        .unwrap()
                        .set_metadata(app.get_player_title().as_str(), Some(duration));
                }
                app.set_player_duration(duration as f32);
                app.set_player_duration_label(label.into());
            });
        }
        ("demuxer-cache-time", PropertyData::Double(cache_time)) => {
            if let Some(fraction) = throttle.cache_fraction(cache_time) {
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.set_player_buffered_fraction(fraction);
                });
            }
        }
        ("volume", PropertyData::Double(volume)) => {
            let _ = weak.upgrade_in_event_loop(move |app| app.set_player_volume(volume as f32));
        }
        ("mute", PropertyData::Flag(muted)) => {
            let _ = weak.upgrade_in_event_loop(move |app| app.set_player_muted(muted));
        }
        ("sub-text", PropertyData::Str(text)) | ("sub-text", PropertyData::OsdStr(text)) => {
            let text = text.to_owned();
            let _ =
                weak.upgrade_in_event_loop(move |app| app.set_player_subtitle_text(text.into()));
        }
        ("sid", PropertyData::Str(track_id)) | ("sid", PropertyData::OsdStr(track_id)) => {
            let track_id = normalize_track_id(track_id).to_owned();
            let _ = weak.upgrade_in_event_loop(move |app| {
                app.set_player_selected_subtitle(track_id.into())
            });
        }
        ("aid", PropertyData::Str(track_id)) | ("aid", PropertyData::OsdStr(track_id)) => {
            let track_id = normalize_track_id(track_id).to_owned();
            let _ = weak
                .upgrade_in_event_loop(move |app| app.set_player_selected_audio(track_id.into()));
        }
        _ => {}
    }
}

fn apply_tracks(app: &AppWindow, tracks: PlayerTracks) {
    app.set_player_bitmap_subtitles(tracks.bitmap_subtitles);
    app.set_player_subtitle_tracks(ModelRc::from(Rc::new(VecModel::from(tracks.subtitles))));
    app.set_player_selected_subtitle(tracks.selected_subtitle);
    app.set_player_audio_tracks(ModelRc::from(Rc::new(VecModel::from(tracks.audio))));
    app.set_player_selected_audio(tracks.selected_audio);
}

/// Read the track list and remember its metadata for the current file.
fn read_tracks_cached(mpv: &Mpv, playback_state: &Arc<Mutex<PlayerPlaybackState>>) -> PlayerTracks {
    let tracks = read_tracks(mpv);
    let mut state = playback_state.lock().unwrap();
    // While a replacement file opens, the list may still describe the old one.
    if state.subtitles.ready {
        state.subtitle_meta = tracks.subtitle_meta.clone();
        state.audio_meta = tracks.audio_meta.clone();
    }
    tracks
}

fn read_tracks(mpv: &Mpv) -> PlayerTracks {
    // One native node read for the whole list instead of ~10 property reads
    // (each a round trip through mpv's core lock) per track.
    let entries = mpv_nodes::track_list(mpv).unwrap_or_else(|e| {
        tracing::debug!("could not read mpv track-list: {e}");
        Vec::new()
    });
    let mut subtitles = vec![PlayerTrack {
        id: SharedString::from(""),
        name: SharedString::from("Off"),
        detail: SharedString::from(""),
    }];
    let mut subtitle_meta = Vec::new();
    let mut audio = Vec::new();
    let mut audio_meta = Vec::new();
    let mut selected_subtitle = SharedString::from("");
    let mut bitmap_subtitles = false;
    let mut selected_audio = SharedString::from("");

    for entry in entries {
        let mpv_nodes::TrackEntry {
            kind,
            id,
            selected,
            default,
            forced,
            external,
            external_filename,
            lang,
            title,
            codec,
        } = entry;
        if kind != "sub" && kind != "audio" {
            continue;
        }
        let id_string = id.to_string();

        let label_base = if kind == "sub" { "Subtitle" } else { "Audio" };
        let name = title
            .clone()
            .or(lang.clone())
            .unwrap_or_else(|| format!("{label_base} {id}"));
        let mut detail_parts = Vec::new();
        if let Some(lang) = &lang {
            detail_parts.push(lang.to_uppercase());
        }
        if let Some(codec) = &codec {
            detail_parts.push(codec.to_uppercase());
        }
        if default {
            detail_parts.push("Default".to_string());
        }
        let detail = detail_parts.join(" · ");

        let track = PlayerTrack {
            id: SharedString::from(id_string.as_str()),
            name: SharedString::from(name),
            detail: SharedString::from(detail),
        };
        let meta = TrackMetadata {
            id,
            lang,
            title,
            codec: codec.clone(),
            forced,
            external,
            external_filename,
            ordinal_in_lang: 0,
        };

        if kind == "sub" {
            if selected {
                selected_subtitle = SharedString::from(id_string.as_str());
                bitmap_subtitles = matches!(
                    codec.as_deref(),
                    Some("hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub")
                );
            }
            subtitles.push(track);
            subtitle_meta.push(meta);
        } else {
            if selected {
                selected_audio = SharedString::from(id_string.as_str());
            }
            audio.push(track);
            audio_meta.push(meta);
        }
    }

    assign_ordinals(&mut subtitle_meta);
    assign_ordinals(&mut audio_meta);

    PlayerTracks {
        subtitles,
        subtitle_meta,
        selected_subtitle,
        bitmap_subtitles,
        audio,
        audio_meta,
        selected_audio,
    }
}

fn get_string(mpv: &Mpv, name: &str) -> Option<String> {
    mpv.get_property::<String>(name)
        .ok()
        .filter(|s| !s.is_empty())
}

fn get_f64(mpv: &Mpv, name: &str) -> Option<f64> {
    mpv.get_property::<f64>(name).ok()
}

fn normalize_track_id(track_id: &str) -> &str {
    if track_id == "no" || track_id == "auto" {
        ""
    } else {
        track_id
    }
}

fn format_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "0:00".to_string();
    }
    let seconds = seconds.round() as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}
