//! Downloads page, library folder setting, and the download buttons on other pages.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use tracing::warn;

use crate::downloads::{Added, DownloadService, Group, Located, View, ViewState};
use crate::player::{EmbeddedPlayer, PlaybackQueueItem};
use crate::{AppWindow, DownloadRow, Downloads};

use super::files::tree_index;
use super::state::UiState;
use super::toast::{self, ToastKind};
use super::util::format_size;
use super::{Services, VIEW_DOWNLOADS};

const TICK: Duration = Duration::from_millis(500);
/// Rescan the library at least this often, to notice files added or deleted outside the app.
const RESCAN: Duration = Duration::from_secs(120);

thread_local! {
    static TIMER: slint::Timer = slint::Timer::default();
}

#[derive(Default)]
struct PageState {
    expanded: HashSet<String>,
    speeds: HashMap<u64, Speed>,
    finished: Option<(HashSet<u64>, HashSet<u64>)>,
    revision: (u64, u64),
    generation: i32,
    /// Library folder and file tree of the last scan, and when it ran.
    scanned: Option<(Option<PathBuf>, Option<String>, u64, Instant)>,
    pending_delete: Option<(u64, PathBuf)>,
}

struct Speed {
    at: Instant,
    done: u64,
    per_second: f64,
}

impl Speed {
    fn update(&mut self, done: u64, now: Instant) {
        let elapsed = now.duration_since(self.at).as_secs_f64();
        if elapsed < 0.25 {
            return;
        }
        // The computer slept: averaging over that would show days left.
        if elapsed > 5.0 {
            self.at = now;
            self.done = done;
            return;
        }
        let current = done.saturating_sub(self.done) as f64 / elapsed;
        // Smooth over a few seconds; pieces arrive in bursts.
        self.per_second += (current - self.per_second) * (elapsed / 3.0).min(1.0);
        self.at = now;
        self.done = done;
    }
}

struct Page {
    service: Arc<DownloadService>,
    state: RefCell<PageState>,
    rows: Rc<VecModel<DownloadRow>>,
}

pub(crate) fn install(
    app: &AppWindow,
    services: &Services,
    state: &UiState,
    embedded_player: &EmbeddedPlayer,
) {
    let service = services.downloads.clone();
    let config = services.config.clone();
    let rt = services.rt.clone();
    let tree = state.tree.clone();
    let page = Rc::new(Page {
        service: service.clone(),
        state: RefCell::default(),
        rows: Rc::new(VecModel::default()),
    });
    let ui = app.global::<Downloads>();
    ui.set_rows(ModelRc::from(page.rows.clone()));
    ui.set_enabled(config.show_downloads());
    show_library(app, config.library_dir().as_deref());

    show_limits(app, &config);

    ui.on_file_state({
        let service = service.clone();
        move |id, _revision| {
            let Ok(id) = id.parse::<u64>() else { return 0 };
            if service.is_unfinished(id) {
                1
            } else if service.library.is_on_device(id) {
                2
            } else {
                0
            }
        }
    });

    ui.on_set_enabled({
        let weak = app.as_weak();
        let config = config.clone();
        move |enabled| {
            let Some(app) = weak.upgrade() else { return };
            if let Err(err) = config.set_show_downloads(enabled) {
                toast::show(
                    &app,
                    ToastKind::Error,
                    "Could not save the Downloads setting",
                    err.to_string(),
                );
            }
            app.global::<Downloads>()
                .set_enabled(config.show_downloads());
        }
    });

    ui.on_change_limits({
        let weak = app.as_weak();
        let config = config.clone();
        let service = service.clone();
        move |at_once, connections, speed_limit| {
            let Some(app) = weak.upgrade() else { return };
            let saved = config
                .set_downloads_at_once(at_once.max(1) as usize)
                .and_then(|()| config.set_download_connections(connections.max(1) as usize))
                .and_then(|()| config.set_download_speed_limit_mb(speed_limit.max(0) as u32));
            if let Err(err) = saved {
                toast::show(
                    &app,
                    ToastKind::Error,
                    "Could not save the download settings",
                    err.to_string(),
                );
            }
            show_limits(&app, &config);
            service.apply_settings();
        }
    });

    ui.on_choose_library({
        let weak = app.as_weak();
        let config = config.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                choose_library(&app, &config);
            }
        }
    });

    ui.on_open_library({
        let weak = app.as_weak();
        let config = config.clone();
        move || {
            let (Some(app), Some(dir)) = (weak.upgrade(), config.library_dir()) else {
                return;
            };
            if let Err(err) = open::that_detached(&dir) {
                toast::show(
                    &app,
                    ToastKind::Error,
                    "Could not open the folder",
                    err.to_string(),
                );
            }
        }
    });

    ui.on_download({
        let weak = app.as_weak();
        let service = service.clone();
        let config = config.clone();
        let rt = rt.clone();
        let tree = tree.clone();
        move |id| {
            let (Some(app), Ok(id)) = (weak.upgrade(), id.parse::<u64>()) else {
                return;
            };
            let index = tree_index(&tree.read().unwrap());
            let Some((entry, path)) = index.entry(id) else {
                return;
            };
            if !library_ready(&app, &config) {
                return;
            }
            let folders = folder_names(path);
            let file = entry.file;
            let service = service.clone();
            let weak = weak.clone();
            if file.file_type != "FOLDER" {
                let name = file.name.clone();
                rt.spawn_blocking(move || {
                    let added = service.enqueue(vec![(file, folders)], None);
                    report(&weak, name, added);
                });
                return;
            }
            toast::show(&app, ToastKind::Info, "Listing folder", &file.name);
            rt.spawn(async move {
                let name = file.name.clone();
                let group = Group {
                    key: file.id.to_string(),
                    name: name.clone(),
                };
                match service.list_folder(file, folders).await {
                    Ok(files) => {
                        let _ = tokio::task::spawn_blocking(move || {
                            let added = service.enqueue(files, Some(group));
                            report(&weak, name, added);
                        })
                        .await;
                    }
                    Err(err) => {
                        warn!("listing a folder to download failed: {err}");
                        report(&weak, name, Err("Could not list the folder.".into()));
                    }
                }
            });
        }
    });

    ui.on_download_season({
        let weak = app.as_weak();
        let service = service.clone();
        let config = config.clone();
        let rt = rt.clone();
        let tree = tree.clone();
        move || {
            let Some(app) = weak.upgrade() else { return };
            let index = tree_index(&tree.read().unwrap());
            let files: Vec<Located> = app
                .get_tv_show_episodes()
                .iter()
                .filter_map(|episode| index.entry(episode.file_id.parse().ok()?))
                .map(|(entry, path)| (entry.file, folder_names(path)))
                .collect();
            if files.is_empty() || !library_ready(&app, &config) {
                return;
            }
            let name = format!(
                "{} · {}",
                app.get_tv_show_title(),
                app.get_tv_show_season_block_title()
            );
            let group = Group {
                key: format!("season:{name}"),
                name: name.clone(),
            };
            let service = service.clone();
            let weak = weak.clone();
            rt.spawn_blocking(move || {
                let added = service.enqueue(files, Some(group));
                report(&weak, name, added);
            });
        }
    });

    ui.on_remove_local({
        let weak = app.as_weak();
        let page = page.clone();
        move |id| {
            let (Some(app), Some(id)) = (weak.upgrade(), row_file_id(&id)) else {
                return;
            };
            let ui = app.global::<Downloads>();
            let Some(path) = page.service.local_path(id) else {
                // It is gone already, so only the list needs to catch up.
                page.service.remove(&[id]);
                page.state.borrow_mut().scanned = None;
                return;
            };
            ui.set_confirm_title("Remove the local copy?".into());
            ui.set_confirm_subject(path.to_string_lossy().as_ref().into());
            ui.set_confirm_message("The file stays on put.io if it is still there.".into());
            ui.set_confirm_label("Remove".into());
            ui.set_confirm_open(true);
            page.state.borrow_mut().pending_delete = Some((id, path));
        }
    });

    ui.on_confirmed({
        let weak = app.as_weak();
        let page = page.clone();
        let rt = rt.clone();
        move || {
            let Some((id, path)) = page.state.borrow_mut().pending_delete.take() else {
                return;
            };
            let service = page.service.clone();
            let weak = weak.clone();
            rt.spawn_blocking(move || {
                let result = service.delete_local(id, &path);
                let _ = weak.upgrade_in_event_loop(move |app| match result {
                    Ok(()) => toast::show(
                        &app,
                        ToastKind::Success,
                        "Local copy removed",
                        file_name(&path),
                    ),
                    Err(err) => toast::show(
                        &app,
                        ToastKind::Error,
                        "Could not remove the local copy",
                        err.to_string(),
                    ),
                });
            });
        }
    });

    ui.on_toggle_group({
        let weak = app.as_weak();
        let page = page.clone();
        move |id| {
            {
                let mut state = page.state.borrow_mut();
                let key = id.to_string();
                if !state.expanded.remove(&key) {
                    state.expanded.insert(key);
                }
            }
            if let Some(app) = weak.upgrade() {
                page.show(&app);
            }
        }
    });

    ui.on_refresh({
        let weak = app.as_weak();
        let page = page.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                page.show(&app);
            }
        }
    });

    ui.on_play({
        let weak = app.as_weak();
        let page = page.clone();
        let player = embedded_player.clone();
        move |id| {
            let (Some(app), Some(id)) = (weak.upgrade(), row_file_id(&id)) else {
                return;
            };
            let views = page.service.views();
            let Some(selected) = views.iter().find(|view| view.id == id) else {
                return;
            };
            let queue = views
                .iter()
                .filter(|view| {
                    view.id == id
                        || (selected.group.is_some()
                            && view.group == selected.group
                            && view.playable
                            && view.state == ViewState::Done)
                })
                .map(|view| PlaybackQueueItem {
                    file_id: view.id,
                    title: view.name.clone(),
                    meta: format_size(view.size),
                    episode: None,
                })
                .collect();
            player.play_queue(&app, queue, id);
        }
    });

    // Pause, resume and remove work the same on one file, a folder, or everything.
    type Act = fn(&Arc<DownloadService>, &[u64]);
    let act = |run: Act| {
        let weak = app.as_weak();
        let page = page.clone();
        move |id: &str| {
            let ids = page.ids(id);
            run(&page.service, &ids);
            if let Some(app) = weak.upgrade() {
                page.show(&app);
            }
        }
    };
    let (pause, resume, remove) = (
        act(DownloadService::pause),
        act(DownloadService::resume),
        act(DownloadService::remove),
    );
    ui.on_pause({
        let pause = pause.clone();
        move |id| pause(&id)
    });
    ui.on_pause_all(move || pause("all"));
    ui.on_resume({
        let resume = resume.clone();
        move |id| resume(&id)
    });
    ui.on_resume_all(move || resume("all"));
    ui.on_remove({
        let remove = remove.clone();
        move |id| remove(&id)
    });
    ui.on_clear_done(move || remove("done"));

    let weak = app.as_weak();
    TIMER.with(|timer| {
        timer.start(slint::TimerMode::Repeated, TICK, move || {
            let Some(app) = weak.upgrade() else { return };
            page.service.pump();
            page.tick(&app);

            // Follow the library folder and the put.io tree with the "on this device" marks.
            let current = {
                let tree = tree.read().unwrap();
                (
                    page.service.library.root(),
                    tree.last_refresh.clone(),
                    tree.total_files,
                )
            };
            let mut state = page.state.borrow_mut();
            let fresh = state
                .scanned
                .as_ref()
                .is_some_and(|(root, at, files, when)| {
                    (root, at, files) == (&current.0, &current.1, &current.2)
                        && when.elapsed() < RESCAN
                });
            if !fresh {
                state.scanned = Some((current.0, current.1, current.2, Instant::now()));
                let library = page.service.library.clone();
                let tree = tree.clone();
                rt.spawn_blocking(move || {
                    let root = tree.read().unwrap().root.clone();
                    library.refresh(&root);
                });
            }
        });
    });
}

fn show_limits(app: &AppWindow, config: &crate::storage::config::ConfigStore) {
    let ui = app.global::<Downloads>();
    ui.set_at_once(config.downloads_at_once() as i32);
    ui.set_connections(config.download_connections() as i32);
    ui.set_speed_limit(config.download_speed_limit_mb() as i32);
}

fn show_library(app: &AppWindow, dir: Option<&Path>) {
    let label = dir.map(|d| d.to_string_lossy().into_owned());
    app.global::<Downloads>()
        .set_library_dir(label.unwrap_or_default().into());
}

/// Ask for a library folder. Returns whether one was chosen.
fn choose_library(app: &AppWindow, config: &crate::storage::config::ConfigStore) -> bool {
    let mut dialog = rfd::FileDialog::new().set_title("Choose a folder for downloads");
    if let Some(dir) = config.library_dir().filter(|dir| dir.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    let Some(dir) = dialog.pick_folder() else {
        return false;
    };
    let saved = config.set_library_dir(&dir);
    if let Err(err) = &saved {
        toast::show(
            app,
            ToastKind::Error,
            "Could not use this folder",
            err.to_string(),
        );
    }
    show_library(app, config.library_dir().as_deref());
    saved.is_ok()
}

fn library_ready(app: &AppWindow, config: &crate::storage::config::ConfigStore) -> bool {
    match config.library_dir() {
        None => choose_library(app, config),
        Some(dir) if dir.is_dir() => true,
        Some(dir) => {
            toast::show(
                app,
                ToastKind::Error,
                "Library folder not available",
                format!(
                    "{} is missing. Connect the drive, or change the folder in Settings.",
                    dir.display()
                ),
            );
            false
        }
    }
}

/// Folder names of a tree path, without the put.io root.
fn folder_names(path: Vec<(u64, String)>) -> Vec<String> {
    path.into_iter()
        .filter(|(id, _)| *id != 0)
        .map(|(_, name)| name)
        .collect()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn plural(n: usize) -> String {
    match n {
        1 => "1 file".into(),
        n => format!("{n} files"),
    }
}

fn describe(added: Added) -> (&'static str, String) {
    let skipped = match (added.on_device, added.known) {
        (0, 0) => String::new(),
        (here, 0) => format!("{} already on this device", plural(here)),
        (0, known) => format!("{} already downloading", plural(known)),
        (here, known) => format!("{} already here or downloading", plural(here + known)),
    };
    match (added.queued, skipped.is_empty()) {
        (0, true) => ("Nothing to download", "The folder is empty".into()),
        (0, false) => ("Nothing new to download", skipped),
        (n, true) => ("Download added", plural(n)),
        (n, false) => ("Download added", format!("{}, {skipped}", plural(n))),
    }
}

fn report(weak: &slint::Weak<AppWindow>, name: String, added: Result<Added, String>) {
    let _ = weak.upgrade_in_event_loop(move |app| match added {
        Ok(added) => {
            let (title, detail) = describe(added);
            toast::show(&app, ToastKind::Info, title, format!("{name}: {detail}"));
        }
        Err(err) => toast::show(
            &app,
            ToastKind::Error,
            format!("Could not download {name}"),
            err,
        ),
    });
}

fn row_file_id(id: &str) -> Option<u64> {
    id.strip_prefix("f:").unwrap_or(id).parse().ok()
}

impl Page {
    /// The files a row stands for.
    fn ids(&self, row: &str) -> Vec<u64> {
        let views = self.service.views();
        let group = row.strip_prefix("g:");
        let file = row_file_id(row);
        views
            .iter()
            .filter(|view| match row {
                "all" => view.state != ViewState::Done,
                "done" => view.state == ViewState::Done,
                _ => match group {
                    Some(key) => view.group.as_ref().is_some_and(|g| g.key == key),
                    None => Some(view.id) == file,
                },
            })
            .map(|view| view.id)
            .collect()
    }

    /// Regular update: cheap unless something is running or has changed.
    fn tick(&self, app: &AppWindow) {
        let revision = (self.service.revision(), self.service.library.revision());
        let (changed, busy) = {
            let mut state = self.state.borrow_mut();
            let changed = state.revision != revision;
            state.revision = revision;
            if changed {
                state.generation = state.generation.wrapping_add(1);
                app.global::<Downloads>().set_revision(state.generation);
            }
            (changed, !state.speeds.is_empty())
        };
        if changed || busy {
            self.show(app);
        }
    }

    fn show(&self, app: &AppWindow) {
        let views = self.service.views();
        let ui = app.global::<Downloads>();
        let state = &mut *self.state.borrow_mut();
        update_speeds(&mut state.speeds, &views);
        announce(app, &mut state.finished, &views);

        let count = |f: fn(&ViewState) -> bool| views.iter().filter(|v| f(&v.state)).count() as i32;
        ui.set_total_count(views.len() as i32);
        ui.set_active_count(count(is_active));
        ui.set_done_count(count(|s| *s == ViewState::Done));
        ui.set_failed_count(count(|s| matches!(s, ViewState::Failed(_))));
        ui.set_can_pause_all(views.iter().any(|v| can_pause(&v.state)));
        ui.set_can_resume_all(views.iter().any(|v| v.state == ViewState::Paused));
        ui.set_status(overall_status(&views, &state.speeds).into());

        if app.get_view() == VIEW_DOWNLOADS {
            let query = ui.get_query().trim().to_lowercase();
            let rows = build_rows(&views, state, ui.get_filter(), &query);
            sync_rows(&self.rows, rows);
        }
    }
}

/// Change only what differs, so hovering and scrolling are not disturbed twice a second.
fn sync_rows(model: &VecModel<DownloadRow>, rows: Vec<DownloadRow>) {
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (index, row) in rows.into_iter().enumerate() {
        if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}

fn is_active(state: &ViewState) -> bool {
    !matches!(state, ViewState::Done | ViewState::Failed(_))
}

fn is_running(state: &ViewState) -> bool {
    matches!(
        state,
        ViewState::Downloading | ViewState::Waiting | ViewState::Checking(_)
    )
}

fn can_pause(state: &ViewState) -> bool {
    is_running(state) || *state == ViewState::Queued
}

fn can_resume(state: &ViewState) -> bool {
    matches!(
        state,
        ViewState::Paused | ViewState::Pausing | ViewState::Failed(_)
    )
}

fn update_speeds(speeds: &mut HashMap<u64, Speed>, views: &[View]) {
    let now = Instant::now();
    speeds.retain(|id, _| {
        views
            .iter()
            .any(|view| view.id == *id && is_running(&view.state))
    });
    for view in views.iter().filter(|view| is_running(&view.state)) {
        speeds
            .entry(view.id)
            .or_insert(Speed {
                at: now,
                done: view.done,
                per_second: 0.0,
            })
            .update(view.done, now);
    }
}

/// Tell the user when the queue is through, or something in it failed.
fn announce(app: &AppWindow, known: &mut Option<(HashSet<u64>, HashSet<u64>)>, views: &[View]) {
    let ids = |f: fn(&ViewState) -> bool| -> HashSet<u64> {
        views
            .iter()
            .filter(|view| f(&view.state))
            .map(|view| view.id)
            .collect()
    };
    let unfinished = ids(is_active);
    let failed = ids(|state| matches!(state, ViewState::Failed(_)));
    // Nothing is news right after the app has started.
    if let Some((was_unfinished, was_failed)) = known {
        if let Some(view) = views
            .iter()
            .find(|view| failed.contains(&view.id) && !was_failed.contains(&view.id))
        {
            if let ViewState::Failed(reason) = &view.state {
                toast::show(
                    app,
                    ToastKind::Error,
                    "Download failed",
                    format!("{}: {reason}", view.name),
                );
            }
        } else if unfinished.is_empty() {
            let done: Vec<_> = views
                .iter()
                .filter(|v| v.state == ViewState::Done && was_unfinished.contains(&v.id))
                .collect();
            if let [view] = done[..] {
                toast::show(app, ToastKind::Success, "Download finished", &view.name);
            } else if !done.is_empty() {
                toast::show(
                    app,
                    ToastKind::Success,
                    "Downloads finished",
                    "Everything in the queue is on this device.",
                );
            }
        }
    }
    *known = Some((unfinished, failed));
}

fn time_left(bytes: u64, per_second: f64) -> Option<String> {
    if per_second < 1024.0 {
        return None;
    }
    let seconds = (bytes as f64 / per_second) as u64;
    Some(match seconds {
        0..=59 => format!("{}s left", seconds.max(1)),
        60..=3599 => format!("{}m left", seconds / 60),
        _ => format!("{}h {}m left", seconds / 3600, seconds % 3600 / 60),
    })
}

fn speed_label(per_second: f64) -> String {
    format!("{}/s", format_size(per_second as u64))
}

fn overall_status(views: &[View], speeds: &HashMap<u64, Speed>) -> String {
    let running: Vec<_> = views.iter().filter(|v| is_running(&v.state)).collect();
    if running.is_empty() {
        return String::new();
    }
    if running.iter().all(|v| v.state == ViewState::Waiting) {
        return "Waiting for connection".into();
    }
    let per_second: f64 = speeds.values().map(|s| s.per_second).sum();
    let left = views
        .iter()
        .filter(|v| can_pause(&v.state))
        .map(|v| v.size - v.done)
        .sum();
    let mut parts = vec![speed_label(per_second)];
    parts.extend(time_left(left, per_second));
    parts.join(" · ")
}

fn state_code(state: &ViewState) -> i32 {
    match state {
        ViewState::Downloading | ViewState::Checking(_) => 0,
        ViewState::Waiting => 1,
        ViewState::Done => 2,
        ViewState::Failed(_) => 3,
        ViewState::Paused | ViewState::Pausing => 4,
        ViewState::Queued => 5,
    }
}

fn fraction(done: u64, size: u64) -> f32 {
    if size == 0 {
        return 1.0;
    }
    (done as f64 / size as f64) as f32
}

fn file_row(view: &View, speed: Option<&Speed>, nested: bool) -> DownloadRow {
    let amount = format!("{} of {}", format_size(view.done), format_size(view.size));
    let (meta, progress) = match &view.state {
        ViewState::Downloading => {
            let per_second = speed.map_or(0.0, |s| s.per_second);
            let mut parts = vec![amount, speed_label(per_second)];
            parts.extend(time_left(view.size - view.done, per_second));
            (parts.join(" · "), fraction(view.done, view.size))
        }
        ViewState::Waiting => (
            format!("Waiting for connection · {amount}"),
            fraction(view.done, view.size),
        ),
        ViewState::Checking(checked) => ("Checking the file".into(), *checked),
        ViewState::Queued if view.done > 0 => (
            format!("In queue · {amount}"),
            fraction(view.done, view.size),
        ),
        ViewState::Queued => (format!("In queue · {}", format_size(view.size)), 0.0),
        ViewState::Pausing => ("Pausing…".into(), fraction(view.done, view.size)),
        ViewState::Paused => (format!("Paused · {amount}"), fraction(view.done, view.size)),
        ViewState::Failed(reason) => (reason.clone(), fraction(view.done, view.size)),
        ViewState::Done => (
            match view.folder.as_str() {
                "" => format_size(view.size),
                folder => format!("{} · {folder}", format_size(view.size)),
            },
            1.0,
        ),
    };
    let done = view.state == ViewState::Done;
    DownloadRow {
        id: format!("f:{}", view.id).into(),
        title: view.name.as_str().into(),
        meta: meta.into(),
        state: state_code(&view.state),
        progress,
        is_group: false,
        expanded: false,
        nested,
        can_pause: can_pause(&view.state),
        can_resume: can_resume(&view.state),
        can_play: done && view.playable,
        on_device: done,
    }
}

fn group_row(group: &Group, all: &[&View], expanded: bool, per_second: f64) -> DownloadRow {
    let size: u64 = all.iter().map(|v| v.size).sum();
    let done: u64 = all.iter().map(|v| v.done).sum();
    let finished = all.iter().filter(|v| v.state == ViewState::Done).count();
    let failed = all
        .iter()
        .filter(|v| matches!(v.state, ViewState::Failed(_)))
        .count();
    let any = |f: fn(&ViewState) -> bool| all.iter().any(|v| f(&v.state));
    // What matters most about the files inside, in order.
    let state = if finished == all.len() {
        2
    } else if any(|s| matches!(s, ViewState::Downloading | ViewState::Checking(_))) {
        0
    } else if any(|s| *s == ViewState::Waiting) {
        1
    } else if any(|s| *s == ViewState::Queued) {
        5
    } else if failed > 0 {
        3
    } else {
        4
    };
    let mut parts = vec![if finished == all.len() {
        format!("{} · {}", plural(all.len()), format_size(size))
    } else {
        format!(
            "{finished} of {} · {} of {}",
            plural(all.len()),
            format_size(done),
            format_size(size)
        )
    }];
    match state {
        0 => {
            parts.push(speed_label(per_second));
            parts.extend(time_left(size - done, per_second));
        }
        1 => parts.push("Waiting for connection".into()),
        4 => parts.push("Paused".into()),
        5 => parts.push("In queue".into()),
        _ => {}
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    DownloadRow {
        id: format!("g:{}", group.key).into(),
        title: group.name.as_str().into(),
        meta: parts.join(" · ").into(),
        state,
        progress: fraction(done, size),
        is_group: true,
        expanded,
        nested: false,
        can_pause: any(can_pause),
        can_resume: any(can_resume),
        can_play: false,
        on_device: false,
    }
}

fn build_rows(views: &[View], page: &PageState, filter: i32, query: &str) -> Vec<DownloadRow> {
    let shown = |view: &View| {
        let in_tab = match filter {
            1 => is_active(&view.state),
            2 => view.state == ViewState::Done,
            3 => matches!(view.state, ViewState::Failed(_)),
            _ => true,
        };
        let group = view.group.as_ref().map_or("", |g| g.name.as_str());
        in_tab
            && (query.is_empty()
                || view.name.to_lowercase().contains(query)
                || group.to_lowercase().contains(query))
    };
    let mut groups: HashMap<&str, Vec<&View>> = HashMap::new();
    for view in views {
        if let Some(group) = &view.group {
            groups.entry(&group.key).or_default().push(view);
        }
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for view in views {
        let Some(group) = &view.group else {
            if shown(view) {
                rows.push(file_row(view, page.speeds.get(&view.id), false));
            }
            continue;
        };
        if !seen.insert(group.key.as_str()) {
            continue;
        }
        let all = &groups[group.key.as_str()];
        let visible: Vec<_> = all.iter().filter(|view| shown(view)).collect();
        if visible.is_empty() {
            continue;
        }
        let expanded = page.expanded.contains(&format!("g:{}", group.key));
        let per_second = all
            .iter()
            .filter_map(|v| page.speeds.get(&v.id))
            .map(|s| s.per_second)
            .sum();
        rows.push(group_row(group, all, expanded, per_second));
        if expanded {
            rows.extend(
                visible
                    .into_iter()
                    .map(|view| file_row(view, page.speeds.get(&view.id), true)),
            );
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: u64, group: Option<&str>, state: ViewState) -> View {
        View {
            id,
            name: format!("Episode {id}.mkv"),
            folder: "Show".into(),
            group: group.map(|key| Group {
                key: key.into(),
                name: "Show".into(),
            }),
            size: 1000,
            done: if state == ViewState::Done { 1000 } else { 250 },
            playable: true,
            state,
        }
    }

    fn ids(rows: &[DownloadRow]) -> Vec<String> {
        rows.iter().map(|row| row.id.to_string()).collect()
    }

    #[test]
    fn folders_collapse_and_filters_look_inside_them() {
        let views = [
            view(1, Some("9"), ViewState::Done),
            view(2, None, ViewState::Queued),
            view(3, Some("9"), ViewState::Failed("The disk is full".into())),
        ];
        let mut page = PageState::default();
        assert_eq!(ids(&build_rows(&views, &page, 0, "")), ["g:9", "f:2"]);
        page.expanded.insert("g:9".into());
        assert_eq!(
            ids(&build_rows(&views, &page, 0, "")),
            ["g:9", "f:1", "f:3", "f:2"]
        );
        assert_eq!(ids(&build_rows(&views, &page, 3, "")), ["g:9", "f:3"]);
        assert_eq!(ids(&build_rows(&views, &page, 0, "episode 2")), ["f:2"]);
        let group = &build_rows(&views, &page, 3, "")[0];
        assert_eq!(group.state, 3);
        assert!(group.can_resume && !group.can_pause);
        assert_eq!(group.meta, "1 of 2 files · 1 KB of 2 KB · 1 failed");
    }

    #[test]
    fn toasts_say_what_was_skipped() {
        let added = |queued, on_device, known| Added {
            queued,
            on_device,
            known,
        };
        assert_eq!(describe(added(1, 0, 0)).1, "1 file");
        assert_eq!(
            describe(added(3, 2, 0)),
            (
                "Download added",
                "3 files, 2 files already on this device".into()
            )
        );
        assert_eq!(describe(added(0, 1, 0)).0, "Nothing new to download");
        assert_eq!(describe(added(0, 0, 0)).0, "Nothing to download");
    }

    #[test]
    fn remaining_time_reads_naturally() {
        assert_eq!(time_left(5_000_000, 1_000_000.0).unwrap(), "5s left");
        assert_eq!(time_left(600_000_000, 1_000_000.0).unwrap(), "10m left");
        assert_eq!(time_left(7_500_000_000, 1_000_000.0).unwrap(), "2h 5m left");
        assert_eq!(time_left(1, 0.0), None);
    }
}
