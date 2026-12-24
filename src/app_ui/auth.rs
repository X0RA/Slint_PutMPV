//! OAuth device flow state and startup / sign-in callbacks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use tokio::runtime::Runtime;
use tracing::{error, warn};

use crate::putio::client::ApiError;
use crate::putio::types::UnifiedDirectoryTree;
use crate::putio::{self, oauth, PutioClient};
use crate::storage::config::ConfigStore;
use crate::storage::files_store::FilesStore;
use crate::sync::watch_session::WatchSyncService;
use crate::sync::watchlist_sync::WatchlistSyncService;
use crate::AppWindow;

use super::state::{OauthFlow, UiState};
use super::{Services, VIEW_CODE, VIEW_FILES, VIEW_LOADING, VIEW_SPLASH};

static AUTH_SESSION_GEN: AtomicU64 = AtomicU64::new(0);
static OAUTH_FLOW_GEN: AtomicU64 = AtomicU64::new(0);
// Serialize invalidation with disk and model commits on background threads.
static AUTH_COMMIT: Mutex<()> = Mutex::new(());

fn current(generation: u64) -> bool {
    AUTH_SESSION_GEN.load(Ordering::SeqCst) == generation
}

pub(crate) fn session_generation() -> u64 {
    AUTH_SESSION_GEN.load(Ordering::SeqCst)
}

/// Capture the current OAuth token and auth session generation atomically under `AUTH_COMMIT`.
pub(crate) fn current_token_and_generation(cfg: &ConfigStore) -> (String, u64) {
    let _commit = AUTH_COMMIT.lock().unwrap();
    (cfg.oauth_token(), AUTH_SESSION_GEN.load(Ordering::SeqCst))
}

/// Run `commit` under `AUTH_COMMIT` only if `generation` is still the active auth session.
pub(crate) fn commit_if_current(generation: u64, commit: impl FnOnce()) -> bool {
    let _commit = AUTH_COMMIT.lock().unwrap();
    if !current(generation) {
        return false;
    }
    commit();
    true
}

/// put.io device codes are valid for ten minutes from issuance.
const DEVICE_CODE_LIFETIME: Duration = Duration::from_secs(600);

thread_local! {
    /// Ticks the device-code expiry label once a second while the code page is shown.
    static DEVICE_CODE_TIMER: slint::Timer = slint::Timer::default();
}

pub(crate) fn format_compact_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;

    if bytes == 0 {
        return "0 B".to_string();
    }
    let b = bytes as f64;
    if b >= TB {
        let s = format!("{:.2}", b / TB);
        let trimmed = s.strip_suffix(".00").unwrap_or(&s);
        format!("{trimmed} TB")
    } else if b >= GB {
        let s = format!("{:.2}", b / GB);
        let trimmed = s.strip_suffix(".00").unwrap_or(&s);
        format!("{trimmed} GB")
    } else if b >= MB {
        format!("{} MB", (b / MB).round() as u64)
    } else if b >= KB {
        format!("{} KB", (b / KB).round() as u64)
    } else {
        format!("{bytes} B")
    }
}

fn format_storage_share(part: u64, cap: u64, cap_label: &str) -> String {
    if cap == 0 {
        return String::new();
    }
    let pct = ((part as f64) / (cap as f64) * 100.0).clamp(0.0, 100.0);
    format!("{pct:.1}% of {cap_label}")
}

pub(crate) fn apply_account_storage(app: &AppWindow, storage: &oauth::AccountStorageInfo) {
    let total_used = storage.disk_used.max(storage.trash_size);
    let trash = storage.trash_size;
    let active_used = total_used.saturating_sub(trash);
    let cap = storage.disk_size.max(total_used);
    let free = cap.saturating_sub(total_used);

    if cap > 0 {
        let cap_label = format_compact_bytes(cap);
        let total_label = format!("{} / {cap_label}", format_compact_bytes(total_used));
        let cap_f = cap as f64;
        app.set_account_storage_label(total_label.into());
        app.set_account_storage_used_fraction(((active_used as f64) / cap_f).clamp(0.0, 1.0) as f32);
        app.set_account_storage_trash_fraction(((trash as f64) / cap_f).clamp(0.0, 1.0) as f32);
        app.set_account_storage_fill_fraction(((total_used as f64) / cap_f).clamp(0.0, 1.0) as f32);
        app.set_account_storage_used_size(format_compact_bytes(active_used).into());
        app.set_account_storage_used_pct(format_storage_share(active_used, cap, &cap_label).into());
        app.set_account_storage_trash_size(format_compact_bytes(trash).into());
        app.set_account_storage_trash_pct(format_storage_share(trash, cap, &cap_label).into());
        app.set_account_storage_free_size(format_compact_bytes(free).into());
        app.set_account_storage_free_pct(format_storage_share(free, cap, &cap_label).into());
    } else {
        clear_account_storage(app);
    }
}

pub(crate) fn clear_account_storage(app: &AppWindow) {
    app.set_account_storage_label("".into());
    app.set_account_storage_used_fraction(0.0);
    app.set_account_storage_trash_fraction(0.0);
    app.set_account_storage_fill_fraction(0.0);
    app.set_account_storage_used_size("".into());
    app.set_account_storage_used_pct("".into());
    app.set_account_storage_trash_size("".into());
    app.set_account_storage_trash_pct("".into());
    app.set_account_storage_free_size("".into());
    app.set_account_storage_free_pct("".into());
}

pub(crate) fn spawn_storage_refresh(
    weak: slint::Weak<AppWindow>,
    client: PutioClient,
    token: String,
    generation: u64,
    rt: &Arc<Runtime>,
) {
    if token.is_empty() {
        return;
    }
    rt.spawn(async move {
        if let Ok(Some(storage)) = oauth::fetch_account_storage(&client, &token).await {
            let _ = weak.upgrade_in_event_loop(move |app| {
                if current(generation) {
                    apply_account_storage(&app, &storage);
                }
            });
        }
    });
}

/// `m:ss`, rounding up so the label reads 10:00 at issuance and 0:00 only once expired.
fn format_countdown(remaining: Duration) -> String {
    let secs = remaining.as_millis().div_ceil(1000) as u64;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// put.io's link page, with the device code filled in when there is one.
fn device_link_url(code: &str) -> String {
    if code.is_empty() {
        "https://app.put.io/link".to_string()
    } else {
        format!("https://app.put.io/link?code={code}")
    }
}

/// Pixels per QR module, so the code stays sharp when scaled to fit.
const QR_SCALE: usize = 8;
/// Blank modules scanners need around a QR code.
const QR_QUIET: usize = 4;

/// Black-on-white QR code for `data`; empty if it is too long to encode.
fn qr_image(data: &str) -> slint::Image {
    let Ok(code) = qrcode::QrCode::new(data) else {
        return slint::Image::default();
    };
    let modules = code.width();
    let colors = code.to_colors();
    let side = (modules + QR_QUIET * 2) * QR_SCALE;
    let inside = QR_QUIET..QR_QUIET + modules;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(side as u32, side as u32);
    for (index, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (index % side / QR_SCALE, index / side / QR_SCALE);
        let dark = inside.contains(&x)
            && inside.contains(&y)
            && colors[(y - QR_QUIET) * modules + x - QR_QUIET] == qrcode::Color::Dark;
        let level = if dark { 0 } else { 255 };
        *pixel = slint::Rgb8Pixel {
            r: level,
            g: level,
            b: level,
        };
    }
    slint::Image::from_rgb8(buffer)
}

fn stop_device_code_countdown() {
    DEVICE_CODE_TIMER.with(|timer| timer.stop());
}

/// Show the time left on the device code and keep it live until the user leaves the code page,
/// the flow is superseded, sign-in completes, or the code expires (which returns to splash).
fn start_device_code_countdown(
    app: &AppWindow,
    deadline: Instant,
    active: impl Fn() -> bool + 'static,
) {
    app.set_device_expires(
        format_countdown(deadline.saturating_duration_since(Instant::now())).into(),
    );
    let weak = app.as_weak();
    DEVICE_CODE_TIMER.with(|timer| {
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                let Some(app) = weak.upgrade() else {
                    stop_device_code_countdown();
                    return;
                };
                if !active() || app.get_view() != VIEW_CODE {
                    stop_device_code_countdown();
                    return;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                app.set_device_expires(format_countdown(remaining).into());
                if remaining.is_zero() {
                    stop_device_code_countdown();
                    app.invoke_code_back();
                    app.set_oauth_error("The sign-in code expired. Please try again.".into());
                }
            },
        );
    });
}

struct AuthenticatedSessionRefresh {
    weak: slint::Weak<AppWindow>,
    cfg: Arc<ConfigStore>,
    files_store: Arc<FilesStore>,
    client: PutioClient,
    tree: Arc<RwLock<UnifiedDirectoryTree>>,
    trash_items: Arc<RwLock<Vec<crate::putio::types::PutIoFile>>>,
    sync_profiles: Arc<RwLock<Vec<putio::sync::SyncProfile>>>,
    watch_sync: Arc<WatchSyncService>,
    watchlist_sync: Arc<WatchlistSyncService>,
    token: String,
    generation: u64,
    cached: bool,
}

impl AuthenticatedSessionRefresh {
    async fn run(self) {
        let generation = self.generation;
        let initial_pull = async {
            if !self.cfg.file_state_sync_profile().0.is_empty() {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    self.watch_sync.sync_now(),
                )
                .await
                {
                    Ok(Ok(())) => (),
                    result => warn!("initial watch sync incomplete: {result:?}"),
                }
            }
            self.watch_sync.finish_initial_pull();
        };
        let validate = async {
            let result = oauth::fetch_account_storage(&self.client, &self.token).await;
            if matches!(result, Ok(None) | Err(ApiError::Unauthorized)) {
                let _commit = AUTH_COMMIT.lock().unwrap();
                if current(generation) {
                    let next = AUTH_SESSION_GEN.fetch_add(1, Ordering::SeqCst) + 1;
                    self.watch_sync.finish_initial_pull();
                    clear_session(&self.files_store, &self.watch_sync, &self.watchlist_sync);
                    *self.tree.write().unwrap() = UnifiedDirectoryTree::default();
                    super::files::invalidate_tree_index();
                    self.trash_items.write().unwrap().clear();
                    self.sync_profiles.write().unwrap().clear();
                    let _ = self.weak.upgrade_in_event_loop(move |app| {
                        if current(next) {
                            app.invoke_player_close();
                            app.invoke_files_go_root();
                            app.set_files_trash_open(false);
                            app.set_files_trash_count(0);
                            clear_account_storage(&app);
                            app.set_loading_error(false);
                            app.set_view(VIEW_SPLASH);
                            app.invoke_request_refresh();
                        }
                    });
                }
            } else if let Ok(Some(storage)) = result {
                let cached = self.cached;
                let _ = self.weak.upgrade_in_event_loop(move |app| {
                    if current(generation) {
                        apply_account_storage(&app, &storage);
                        if !cached && app.get_view() == VIEW_LOADING {
                            app.set_view(VIEW_FILES);
                            app.invoke_request_refresh();
                        }
                    }
                });
            }
            result
        };
        let (valid, (), key, mdblist_key, profiles, tree) = tokio::join!(
            validate,
            initial_pull,
            putio::config_kv::get(&self.client, &self.token, putio::config_kv::TMDB_KEY),
            putio::config_kv::get(&self.client, &self.token, putio::config_kv::MDBLIST_KEY),
            putio::sync::list_profiles(&self.client, &self.token, &self.cfg),
            putio::files::build_tree(self.client.clone(), self.token.clone())
        );
        let _commit = AUTH_COMMIT.lock().unwrap();
        if !current(generation) {
            return;
        }
        if let Err(err) = valid {
            warn!("token validation failed: {err}");
            if !self.cached && tree.is_err() {
                let _ = self.weak.upgrade_in_event_loop(move |app| {
                    if current(generation) {
                        app.set_loading_error_message(
                            "Could not reach put.io. Check your connection and retry.".into(),
                        );
                        app.set_loading_error(true);
                        app.set_view(VIEW_LOADING);
                    }
                });
                return;
            }
        }
        if self.cfg.watchlist_enabled() {
            self.watchlist_sync.sync_background();
        }
        match key {
            Ok(value) => {
                if let Err(err) = self.cfg.set_tmdb_putio_key(&value) {
                    warn!("save TMDB key: {err}");
                }
            }
            Err(err) => warn!("refresh TMDB key: {err}"),
        }
        match mdblist_key {
            Ok(value) => {
                if let Err(err) = self.cfg.set_mdblist_putio_key(&value) {
                    warn!("save MDBList key: {err}");
                }
            }
            Err(err) => warn!("refresh MDBList key: {err}"),
        }
        match profiles {
            Ok(value) => *self.sync_profiles.write().unwrap() = value,
            Err(err) => warn!("list profiles: {err}"),
        }
        let refreshed = match tree {
            Ok(tree) => {
                if let Err(err) = self.files_store.write_tree(&tree) {
                    warn!("write tree: {err}");
                }
                *self.tree.write().unwrap() = tree;
                super::files::invalidate_tree_index();
                true
            }
            Err(err) => {
                warn!("refresh tree: {err}");
                false
            }
        };
        let _ = self.weak.upgrade_in_event_loop(move |app| {
            if !current(generation) {
                return;
            }
            if app.get_view() == VIEW_LOADING {
                app.set_view(VIEW_FILES);
            }
            app.invoke_settings_refresh();
            app.invoke_request_refresh();
            if refreshed {
                app.invoke_metadata_criteria_changed();
                app.invoke_auto_metadata_fetch_after_refresh();
            }
        });
    }
}

fn clear_session(files: &FilesStore, watch: &WatchSyncService, watchlist: &WatchlistSyncService) {
    for result in [
        files.clear(),
        watch.clear_account(),
        watchlist.clear_local(),
    ] {
        if let Err(err) = result {
            warn!("clearing signed-in session: {err}");
        }
    }
}

pub(crate) fn install(app: &AppWindow, services: &Services, state: &UiState, rt: &Arc<Runtime>) {
    let weak = app.as_weak();
    let client = services.client.clone();
    let cfg = services.config.clone();
    let oauth_flow = state.oauth_flow.clone();
    let tree = state.tree.clone();
    let trash_items = state.trash_items.clone();
    let files_store = services.files_store.clone();
    let sync_profiles = state.sync_profiles.clone();
    let watch_sync = services.watch_sync.clone();
    let watchlist_sync = services.watchlist_sync.clone();

    app.on_sign_in({
        let weak = weak.clone();
        let client = client.clone();
        let cfg = cfg.clone();
        let rt = rt.clone();
        let oauth_flow = oauth_flow.clone();
        let tree = tree.clone();
        let trash_items = trash_items.clone();
        let files_store = files_store.clone();
        let sync_profiles = sync_profiles.clone();
        let watch_sync = watch_sync.clone();
        let watchlist_sync = watchlist_sync.clone();
        move || {
            let (generation, flow) = {
                let _commit = AUTH_COMMIT.lock().unwrap();
                (
                    AUTH_SESSION_GEN.fetch_add(1, Ordering::SeqCst) + 1,
                    OAUTH_FLOW_GEN.fetch_add(1, Ordering::SeqCst) + 1,
                )
            };
            let active =
                move || current(generation) && flow == OAUTH_FLOW_GEN.load(Ordering::SeqCst);
            if let Some(app) = weak.upgrade() {
                app.set_view(VIEW_LOADING);
                app.set_loading_message("Requesting code…".into());
                app.set_oauth_error("".into());
            }
            let app_id = cfg.put_client_id();
            let weak_inner = weak.clone();
            let client = client.clone();
            let cfg = cfg.clone();
            let oauth_flow_ref = oauth_flow.clone();
            let tree = tree.clone();
            let trash_items = trash_items.clone();
            let files_store = files_store.clone();
            let sync_profiles = sync_profiles.clone();
            let watch_sync = watch_sync.clone();
            let watchlist_sync = watchlist_sync.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            if let Some(previous) = oauth_flow_ref.borrow_mut().cancel.replace(cancel.clone()) {
                previous.store(true, Ordering::Release);
            }
            let rt_inner = rt.clone();
            rt.spawn(async move {
                let code = match oauth::get_device_code(&client, app_id).await {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = format!("Could not fetch code: {e}");
                        error!("{msg}");
                        let _ = weak_inner.upgrade_in_event_loop(move |app| {
                            if !active() {
                                return;
                            }
                            app.set_oauth_error(msg.into());
                            app.set_view(VIEW_SPLASH);
                        });
                        return;
                    }
                };
                let deadline = Instant::now() + DEVICE_CODE_LIFETIME;
                let display = code.to_uppercase();
                let _ = weak_inner.upgrade_in_event_loop(move |app| {
                    if !active() {
                        return;
                    }
                    let chars: Vec<slint::SharedString> = display
                        .chars()
                        .map(|c| slint::SharedString::from(c.to_string()))
                        .collect();
                    app.set_device_code_chars(slint::ModelRc::new(slint::VecModel::from(chars)));
                    app.set_device_code_qr(qr_image(&device_link_url(&display)));
                    app.set_device_code(display.into());
                    app.set_view(VIEW_CODE);
                    start_device_code_countdown(&app, deadline, active);
                });

                loop {
                    if !active() || cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    if !active() || cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    match oauth::poll_token(&client, &code).await {
                        Ok(oauth::PollResult::Pending) => continue,
                        Ok(oauth::PollResult::Token(token)) => {
                            let weak = weak_inner.clone();
                            let _ = weak_inner.upgrade_in_event_loop(move |app| {
                                let _commit = AUTH_COMMIT.lock().unwrap();
                                if !active() {
                                    return;
                                }
                                stop_device_code_countdown();
                                let prepare = || -> anyhow::Result<()> {
                                    files_store.clear()?;
                                    cfg.set_oauth_token(&token)?;
                                    watch_sync.ensure_account(&token)?;
                                    watchlist_sync.ensure_account_for_token(&token)?;
                                    Ok(())
                                };
                                if let Err(err) = prepare() {
                                    clear_session(&files_store, &watch_sync, &watchlist_sync);
                                    error!("starting signed-in session: {err}");
                                    app.set_oauth_error(
                                        format!("Could not save sign-in: {err}").into(),
                                    );
                                    app.set_view(VIEW_SPLASH);
                                    return;
                                }
                                app.set_view(VIEW_LOADING);
                                app.set_loading_message("Loading files…".into());
                                rt_inner.spawn(
                                    AuthenticatedSessionRefresh {
                                        weak,
                                        cfg,
                                        files_store,
                                        client,
                                        tree,
                                        trash_items,
                                        sync_profiles,
                                        watch_sync,
                                        watchlist_sync,
                                        token,
                                        generation,
                                        cached: false,
                                    }
                                    .run(),
                                );
                            });
                            return;
                        }
                        Err(e) => {
                            let msg = format!("OAuth error: {e}");
                            error!("{msg}");
                            let _ = weak_inner.upgrade_in_event_loop(move |app| {
                                if !active() {
                                    return;
                                }
                                app.set_oauth_error(msg.into());
                                app.set_view(VIEW_SPLASH);
                            });
                            return;
                        }
                    }
                }
            });
        }
    });

    app.on_code_back({
        let weak = weak.clone();
        let oauth_flow = oauth_flow.clone();
        move || {
            let _commit = AUTH_COMMIT.lock().unwrap();
            OAUTH_FLOW_GEN.fetch_add(1, Ordering::SeqCst);
            if let Some(c) = oauth_flow.borrow().cancel.clone() {
                c.store(true, Ordering::Relaxed);
            }
            *oauth_flow.borrow_mut() = OauthFlow::default();
            stop_device_code_countdown();
            if let Some(app) = weak.upgrade() {
                app.set_view(VIEW_SPLASH);
            }
        }
    });

    app.on_code_open_link({
        let weak = weak.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let url = device_link_url(&app.get_device_code());
            if let Err(e) = open::that(&url) {
                warn!("could not open browser: {e}");
            }
        }
    });

    app.on_code_copy({
        let weak = weak.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let code = app.get_device_code().to_string();
            if code.is_empty() {
                return;
            }
            match arboard::Clipboard::new() {
                Ok(mut cb) => {
                    if let Err(e) = cb.set_text(code) {
                        warn!("clipboard write failed: {e}");
                    }
                }
                Err(e) => warn!("clipboard init failed: {e}"),
            }
        }
    });

    app.on_code_continue({
        let weak = weak.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                app.set_view(VIEW_FILES);
            }
        }
    });

    let path_stack_logout = state.path_stack.clone();
    let current_folder_logout = state.current_folder.clone();
    let trash_items_logout = state.trash_items.clone();
    app.on_logout({
        let weak = weak.clone();
        let tree = tree.clone();
        let path_stack = path_stack_logout.clone();
        let current_folder = current_folder_logout.clone();
        let trash_items = trash_items_logout.clone();
        let watchlist_sync = watchlist_sync.clone();
        let watch_sync = watch_sync.clone();
        let files_store = files_store.clone();
        let sync_profiles = sync_profiles.clone();
        move || {
            // Stop mpv and end the watch session first, so playback is torn down and its final
            // progress lands before the signed-in account's local state is cleared.
            if let Some(app) = weak.upgrade() {
                app.invoke_player_close();
            }
            stop_device_code_countdown();
            let _commit = AUTH_COMMIT.lock().unwrap();
            AUTH_SESSION_GEN.fetch_add(1, Ordering::SeqCst);
            OAUTH_FLOW_GEN.fetch_add(1, Ordering::SeqCst);
            clear_session(&files_store, &watch_sync, &watchlist_sync);
            watch_sync.finish_initial_pull();
            sync_profiles.write().unwrap().clear();
            *tree.write().unwrap() = UnifiedDirectoryTree::default();
            super::files::invalidate_tree_index();
            *current_folder.borrow_mut() = 0;
            *path_stack.borrow_mut() = vec![(0u64, "put.io".to_string())];
            trash_items.write().unwrap().clear();
            if let Some(app) = weak.upgrade() {
                app.set_files_trash_open(false);
                app.set_files_trash_count(0);
                clear_account_storage(&app);
                app.set_view(VIEW_SPLASH);
                app.invoke_request_refresh();
            }
        }
    });

    app.on_offline_retry({
        let weak = weak.clone();
        let cfg = cfg.clone();
        let files_store = files_store.clone();
        let client = client.clone();
        let tree = tree.clone();
        let trash_items = trash_items.clone();
        let sync_profiles = sync_profiles.clone();
        let watch_sync = watch_sync.clone();
        let watchlist_sync = watchlist_sync.clone();
        let rt = rt.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                app.set_loading_error(false);
                app.set_loading_message("Checking sign-in…".into());
            }
            spawn_startup_check(
                weak.clone(),
                cfg.clone(),
                files_store.clone(),
                client.clone(),
                tree.clone(),
                trash_items.clone(),
                sync_profiles.clone(),
                watch_sync.clone(),
                watchlist_sync.clone(),
                &rt,
            );
        }
    });
}

/// OAuth token check and background tree refresh after UI is wired.
pub(crate) fn run_startup(
    app: &AppWindow,
    services: &Services,
    state: &UiState,
    rt: &Arc<Runtime>,
) {
    spawn_startup_check(
        app.as_weak(),
        services.config.clone(),
        services.files_store.clone(),
        services.client.clone(),
        state.tree.clone(),
        state.trash_items.clone(),
        state.sync_profiles.clone(),
        services.watch_sync.clone(),
        services.watchlist_sync.clone(),
        rt,
    );
}

/// Verify the stored OAuth token. On success, kick off the post-auth session
/// refresh. On a genuine 401, clear the stored token and route to the splash
/// screen. On a network/server error, *preserve* the token and surface an
/// offline-retry UI on the loading view — re-launching against a flaky
/// connection should not wipe valid credentials.
#[allow(clippy::too_many_arguments)]
fn spawn_startup_check(
    weak: slint::Weak<AppWindow>,
    cfg: Arc<ConfigStore>,
    files_store: Arc<FilesStore>,
    client: PutioClient,
    tree: Arc<RwLock<UnifiedDirectoryTree>>,
    trash_items: Arc<RwLock<Vec<crate::putio::types::PutIoFile>>>,
    sync_profiles: Arc<RwLock<Vec<putio::sync::SyncProfile>>>,
    watch_sync: Arc<WatchSyncService>,
    watchlist_sync: Arc<WatchlistSyncService>,
    rt: &Arc<Runtime>,
) {
    let generation = {
        let _commit = AUTH_COMMIT.lock().unwrap();
        AUTH_SESSION_GEN.fetch_add(1, Ordering::SeqCst) + 1
    };
    let token = cfg.oauth_token();
    let Some(app) = weak.upgrade() else {
        return;
    };
    if token.is_empty() {
        watch_sync.finish_initial_pull();
        app.set_view(VIEW_SPLASH);
        return;
    }
    let prepared = watch_sync.ensure_account(&token).and_then(|reset| {
        if reset {
            files_store.clear()?;
        }
        watchlist_sync.ensure_account_for_token(&token)?;
        Ok(())
    });
    if let Err(err) = prepared {
        watch_sync.finish_initial_pull();
        warn!("preparing account cache: {err}");
        app.set_loading_error(true);
        app.set_loading_error_message("Could not prepare the local account cache.".into());
        return;
    }
    let cached_tree = files_store.read_tree().unwrap_or_default();
    let cached = cached_tree.total_files > 0
        || cached_tree.total_folders > 0
        || !cached_tree.root.children.is_empty()
        || !cached_tree.root.files.is_empty();
    *tree.write().unwrap() = cached_tree;
    super::files::invalidate_tree_index();
    if cached {
        watch_sync.begin_initial_pull();
        app.set_view(VIEW_FILES);
        app.invoke_request_refresh();
    }
    rt.spawn(
        AuthenticatedSessionRefresh {
            weak,
            cfg,
            files_store,
            client,
            tree,
            trash_items,
            sync_profiles,
            watch_sync,
            watchlist_sync,
            token,
            generation,
            cached,
        }
        .run(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_page_address_carries_the_device_code() {
        assert_eq!(
            device_link_url("K7M4P9"),
            "https://app.put.io/link?code=K7M4P9"
        );
        assert_eq!(device_link_url(""), "https://app.put.io/link");
    }

    #[test]
    fn qr_code_has_a_quiet_zone_and_dark_modules() {
        let image = qr_image(&device_link_url("K7M4P9"));
        let pixels = image.to_rgb8().expect("qr pixels");
        let side = pixels.width() as usize;
        let at = |module: usize| pixels.as_slice()[module * QR_SCALE * side + module * QR_SCALE].r;
        assert_eq!(pixels.height() as usize, side);
        assert_eq!(at(0), 255, "quiet zone stays white");
        assert_eq!(at(QR_QUIET), 0, "finder pattern starts after it");
    }

    #[test]
    fn device_code_countdown_formats_minutes_and_seconds() {
        assert_eq!(format_countdown(DEVICE_CODE_LIFETIME), "10:00");
        assert_eq!(format_countdown(Duration::from_millis(599_001)), "10:00");
        assert_eq!(format_countdown(Duration::from_secs(599)), "9:59");
        assert_eq!(format_countdown(Duration::from_secs(65)), "1:05");
        assert_eq!(format_countdown(Duration::from_millis(1)), "0:01");
        assert_eq!(format_countdown(Duration::ZERO), "0:00");
    }

    #[test]
    fn compact_bytes_formats_quota_and_trash_cleanly() {
        assert_eq!(format_compact_bytes(0), "0 B");
        assert_eq!(format_compact_bytes(81_144_912_458), "75.57 GB");
        assert_eq!(format_compact_bytes(107_374_182_400), "100 GB");
        assert_eq!(format_compact_bytes(1_099_511_627_776), "1 TB");
        assert_eq!(format_compact_bytes(4_509_715_660), "4.20 GB");
    }
}
