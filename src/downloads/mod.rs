//! Downloads put.io files into a folder on this device.
//!
//! `DownloadService` owns the queue and decides what runs; `engine` moves the bytes of one file;
//! `library` finds finished copies again when something is played.

pub mod engine;
pub mod library;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::putio::client::ApiError;
use crate::putio::types::{DirectoryNode, PutIoFile};
use crate::putio::{self, PutioClient};
use crate::storage::config::ConfigStore;
use crate::storage::files_store::FilesStore;
use crate::storage::{read_json_or_quarantine, write_atomic_compact};

use engine::{Failure, LinkError, Outcome, Phase, Progress};
use library::{Library, Lookup, Wanted};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Left free on the disk so a download never fills it to the last byte.
const DISK_RESERVE: u64 = 256 * 1024 * 1024;

/// Files that were asked for together, such as a folder or a season.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub key: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Waiting for its turn, or running.
    Queued,
    /// Paused by the user, and staying that way until resumed.
    Paused,
    Failed(String),
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Item {
    id: u64,
    name: String,
    size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crc32: Option<String>,
    #[serde(default)]
    playable: bool,
    /// The library folder this download was started for.
    root: PathBuf,
    rel: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<Group>,
    status: Status,
    #[serde(skip)]
    done: u64,
}

impl Item {
    fn part(&self) -> PathBuf {
        self.work_file("part")
    }

    fn state(&self) -> PathBuf {
        self.work_file("json")
    }

    fn work_file(&self, extension: &str) -> PathBuf {
        self.root
            .join(library::WORK_DIR)
            .join(format!("{}.{extension}", self.id))
    }

    fn wanted(&self) -> Wanted {
        Wanted {
            file_id: self.id,
            size: self.size,
            crc32: self.crc32.clone(),
            rel: self.rel.clone(),
        }
    }

    fn remove_partial(&self) {
        for path in [self.part(), self.state()] {
            if let Err(err) = std::fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    warn!("could not delete {}: {err}", path.display());
                }
            }
        }
        // Only succeeds once nothing else is unfinished.
        let _ = std::fs::remove_dir(self.root.join(library::WORK_DIR));
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct QueueFile {
    #[serde(default)]
    items: Vec<Item>,
}

struct Active {
    stop: watch::Sender<bool>,
    progress: Arc<Progress>,
    connections: usize,
}

#[derive(Default)]
struct Inner {
    items: Vec<Item>,
    active: HashMap<u64, Active>,
    closing: bool,
}

/// One queue entry as the Downloads page shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub id: u64,
    pub name: String,
    pub folder: String,
    pub group: Option<Group>,
    pub size: u64,
    pub done: u64,
    pub playable: bool,
    pub state: ViewState,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ViewState {
    Queued,
    Downloading,
    Waiting,
    Checking(f32),
    Pausing,
    Paused,
    Failed(String),
    Done,
}

/// What came of asking for some files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Added {
    pub queued: usize,
    pub on_device: usize,
    /// Already in the queue.
    pub known: usize,
}

/// A file and the names of the put.io folders it is in.
pub type Located = (PutIoFile, Vec<String>);

pub struct DownloadService {
    config: Arc<ConfigStore>,
    client: PutioClient,
    files: Arc<FilesStore>,
    pub library: Arc<Library>,
    http: reqwest::Client,
    limiter: Arc<engine::Limiter>,
    rt: Arc<Runtime>,
    path: PathBuf,
    inner: Mutex<Inner>,
    revision: AtomicU64,
}

impl DownloadService {
    pub fn load(
        dir: &Path,
        config: Arc<ConfigStore>,
        client: PutioClient,
        files: Arc<FilesStore>,
        rt: Arc<Runtime>,
    ) -> Result<Arc<Self>> {
        let library = Library::load(config.clone(), dir.join("library_index.json"))?;
        let path = dir.join("downloads.json");
        let mut queue: QueueFile = read_json_or_quarantine(&path)?;
        for item in &mut queue.items {
            item.done = match item.status {
                Status::Done => item.size,
                _ => engine::saved_bytes(&item.state()),
            };
        }
        let limiter = Arc::new(engine::Limiter::default());
        limiter.set(config.download_speed_limit());
        Ok(Arc::new(Self {
            limiter,
            config,
            client,
            files,
            library: Arc::new(library),
            http: engine::http_client(READ_TIMEOUT)?,
            rt,
            path,
            inner: Mutex::new(Inner {
                items: queue.items,
                ..Default::default()
            }),
            revision: AtomicU64::new(1),
        }))
    }

    /// Changes whenever a download is added, removed or changes state.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn save(&self, inner: &Inner) {
        #[derive(Serialize)]
        struct Borrowed<'a> {
            items: &'a [Item],
        }
        let file = Borrowed {
            items: &inner.items,
        };
        if let Err(err) = write_atomic_compact(&self.path, &file) {
            warn!("could not save the download queue: {err:#}");
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Queue files, skipping what is already here. Reads the disk, so not for the UI thread.
    pub fn enqueue(
        self: &Arc<Self>,
        files: Vec<Located>,
        group: Option<Group>,
    ) -> Result<Added, String> {
        let root = self
            .library
            .root()
            .filter(|root| root.is_dir())
            .ok_or("The library folder is not available.")?;
        let mut added = Added::default();
        let mut wanted = Vec::new();
        for (file, folders) in files {
            let target = Wanted::new(&file, &folders);
            if self.library.already_has(&target) {
                added.on_device += 1;
            } else {
                wanted.push((file, target));
            }
        }
        {
            let mut inner = self.inner.lock().unwrap();
            let mut taken: HashSet<String> = inner
                .items
                .iter()
                .filter(|item| item.root == root)
                .map(|item| folded(&item.rel))
                .collect();
            for (file, target) in wanted {
                if let Some(item) = inner.items.iter_mut().find(|item| item.id == file.id) {
                    match item.status {
                        Status::Queued => added.known += 1,
                        Status::Paused | Status::Failed(_) => {
                            item.status = Status::Queued;
                            added.queued += 1;
                        }
                        // Finished once, but the local copy is gone or outdated.
                        Status::Done => {
                            item.status = Status::Queued;
                            item.root = root.clone();
                            item.size = target.size;
                            item.crc32 = target.crc32;
                            item.done = 0;
                            added.queued += 1;
                        }
                    }
                    continue;
                }
                let mut rel = target.rel.clone();
                let mut n = 1;
                // put.io allows two files with one name in a folder.
                while !taken.insert(folded(&rel)) {
                    rel = library::numbered(&target.rel, n);
                    n += 1;
                }
                inner.items.push(Item {
                    id: file.id,
                    playable: matches!(file.file_type.as_str(), "VIDEO" | "AUDIO"),
                    name: file.name,
                    size: file.size,
                    crc32: file.crc32,
                    root: root.clone(),
                    rel,
                    group: group.clone(),
                    status: Status::Queued,
                    done: 0,
                });
                added.queued += 1;
            }
            self.save(&inner);
        }
        self.pump();
        Ok(added)
    }

    /// Everything in a put.io folder, listed fresh.
    pub async fn list_folder(
        &self,
        folder: PutIoFile,
        parents: Vec<String>,
    ) -> Result<Vec<Located>, ApiError> {
        fn collect(node: DirectoryNode, folders: Vec<String>, out: &mut Vec<Located>) {
            out.extend(node.files.into_iter().map(|file| (file, folders.clone())));
            for child in node.children {
                let mut folders = folders.clone();
                folders.push(
                    child
                        .file
                        .as_ref()
                        .map_or(String::new(), |f| f.name.clone()),
                );
                collect(child, folders, out);
            }
        }
        let mut folders = parents;
        folders.push(folder.name.clone());
        let tree =
            putio::files::list_subtree(self.client.clone(), self.config.oauth_token(), folder)
                .await?;
        let mut files = Vec::new();
        collect(tree, folders, &mut files);
        files.sort_by(|a, b| (&a.1, &a.0.name).cmp(&(&b.1, &b.0.name)));
        Ok(files)
    }

    /// Start whatever may run now. Called on every change and regularly from the UI timer,
    /// which also takes care of signing in and out.
    pub fn pump(self: &Arc<Self>) {
        let signed_in = !self.config.oauth_token().is_empty();
        let mut inner = self.inner.lock().unwrap();
        if inner.closing {
            return;
        }
        if !signed_in {
            for active in inner.active.values() {
                active.stop.send_replace(true);
            }
            return;
        }
        let connections = self.config.download_connections();
        while inner.active.len() < self.config.downloads_at_once() {
            let next = inner
                .items
                .iter()
                .find(|item| item.status == Status::Queued && !inner.active.contains_key(&item.id))
                .cloned();
            let Some(item) = next else { break };
            let (stop, stopped) = watch::channel(false);
            let progress = Arc::new(Progress::default());
            inner.active.insert(
                item.id,
                Active {
                    stop,
                    progress: progress.clone(),
                    connections,
                },
            );
            self.revision.fetch_add(1, Ordering::Relaxed);
            let service = self.clone();
            self.rt.spawn(async move {
                let id = item.id;
                // A panic must not keep the slot occupied forever.
                let run = tokio::spawn({
                    let service = service.clone();
                    async move { service.download(item, progress, connections, stopped).await }
                });
                let result = run
                    .await
                    .unwrap_or_else(|err| Err(Failure::Io(err.to_string())));
                service.finished(id, result);
            });
        }
    }

    fn finished(self: &Arc<Self>, id: u64, result: Result<Option<PathBuf>, Failure>) {
        {
            let mut inner = self.inner.lock().unwrap();
            let done = inner.active.remove(&id).map_or(0, |a| a.progress.done());
            let Some(item) = inner.items.iter_mut().find(|item| item.id == id) else {
                // Cancelled while it was running; `cancel` left the cleanup to us.
                drop(inner);
                self.pump();
                return;
            };
            // Zero when it was stopped before the engine had read the saved state.
            if done > 0 {
                item.done = done;
            }
            match result {
                Ok(Some(path)) => {
                    info!("download {id} finished");
                    item.done = item.size;
                    item.status = Status::Done;
                    if let Ok(rel) = path.strip_prefix(&item.root) {
                        item.rel = rel.to_owned();
                    }
                }
                // Paused, or stopped by signing out or quitting; the status already says so.
                Ok(None) => {}
                // A pause that came in while it was failing does not hide the failure.
                Err(failure) => {
                    warn!("download {id} failed: {failure}");
                    item.status = Status::Failed(failure.to_string());
                }
            }
            self.save(&inner);
        }
        self.pump();
    }

    /// Download one item. `None` means it was stopped.
    async fn download(
        self: &Arc<Self>,
        mut item: Item,
        progress: Arc<Progress>,
        connections: usize,
        mut stop: watch::Receiver<bool>,
    ) -> Result<Option<PathBuf>, Failure> {
        let result = self
            .transfer(&mut item, progress, connections, &mut stop)
            .await;
        // Cancelling removes the item first, so nobody is waiting for these files any more.
        let cancelled = {
            let inner = self.inner.lock().unwrap();
            !inner.items.iter().any(|other| other.id == item.id)
        };
        if cancelled {
            let _ = tokio::task::spawn_blocking(move || item.remove_partial()).await;
            return Ok(None);
        }
        result
    }

    async fn transfer(
        self: &Arc<Self>,
        item: &mut Item,
        progress: Arc<Progress>,
        connections: usize,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Option<PathBuf>, Failure> {
        // A missing folder usually means an unplugged drive. Creating it would put the
        // download somewhere else entirely.
        if !item.root.is_dir() {
            return Err(Failure::Io("the folder is not available".into()));
        }
        let Some(file) = self.current_file(item.id, &progress, stop).await? else {
            return Ok(None);
        };
        if file.size != item.size || file.crc32 != item.crc32 {
            item.size = file.size;
            item.crc32 = file.crc32;
            let mut inner = self.inner.lock().unwrap();
            if let Some(stored) = inner.items.iter_mut().find(|i| i.id == item.id) {
                stored.size = item.size;
                stored.crc32 = item.crc32.clone();
            }
            self.save(&inner);
        }
        let missing = item.size.saturating_sub(engine::saved_bytes(&item.state()));
        if let Ok(free) = fs4::available_space(&item.root) {
            if free < missing + self.reserved_by_others(item.id) + DISK_RESERVE {
                return Err(Failure::DiskFull);
            }
        }

        let link: engine::LinkFn = {
            let (client, config, id) = (self.client.clone(), self.config.clone(), item.id);
            Arc::new(move || {
                let (client, config) = (client.clone(), config.clone());
                Box::pin(async move {
                    putio::stream::resolve_play_url(&client, &config.oauth_token(), id)
                        .await
                        .map_err(link_error)
                })
            })
        };
        let job = engine::Job {
            part: item.part(),
            state: item.state(),
            size: item.size,
            crc32: item.crc32.as_deref().and_then(library::parse_crc32),
            link,
            options: engine::Options {
                connections,
                limiter: self.limiter.clone(),
                ..Default::default()
            },
        };
        match engine::run(self.http.clone(), job, progress, stop.clone()).await? {
            Outcome::Stopped => return Ok(None),
            Outcome::Complete { crc32 } => {
                item.crc32.get_or_insert_with(|| format!("{crc32:08x}"));
            }
        }
        let library = self.library.clone();
        let item = item.clone();
        let placed = tokio::task::spawn_blocking(move || {
            let path = place(&item)?;
            library.record(&path, &item.wanted());
            item.remove_partial();
            Ok::<_, std::io::Error>(path)
        });
        match placed.await {
            Ok(path) => Ok(Some(path?)),
            Err(err) => Err(Failure::Io(err.to_string())),
        }
    }

    /// Ask put.io about the file, for as long as it takes to get an answer.
    async fn current_file(
        &self,
        id: u64,
        progress: &Progress,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Option<PutIoFile>, Failure> {
        let mut wait = Duration::from_secs(1);
        loop {
            let token = self.config.oauth_token();
            let result = tokio::select! {
                result = putio::subtitles::file(&self.client, &token, id) => result,
                _ = stop.wait_for(|stop| *stop) => return Ok(None),
            };
            match result.map_err(link_error) {
                Ok(file) => {
                    progress.set_phase(Phase::Downloading);
                    return Ok(Some(file));
                }
                Err(LinkError::SignedOut) => return Err(Failure::SignedOut),
                Err(LinkError::Gone) => return Err(Failure::Gone),
                Err(LinkError::Refused(reason)) => return Err(Failure::Refused(reason)),
                Err(LinkError::Retry(_)) => {
                    progress.set_phase(Phase::Waiting);
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stop.wait_for(|stop| *stop) => return Ok(None),
            }
            wait = (wait * 2).min(Duration::from_secs(30));
        }
    }

    /// Space the other running downloads still need.
    fn reserved_by_others(&self, id: u64) -> u64 {
        let inner = self.inner.lock().unwrap();
        inner
            .items
            .iter()
            .filter(|item| item.id != id)
            .filter_map(|item| {
                let active = inner.active.get(&item.id)?;
                Some(item.size.saturating_sub(active.progress.done()))
            })
            .sum()
    }

    /// Bring running downloads in line with changed settings.
    pub fn apply_settings(self: &Arc<Self>) {
        self.limiter.set(self.config.download_speed_limit());
        self.stop_outdated();
        self.pump();
    }

    /// Stop downloads that are over the limit or use the wrong number of connections. They stay
    /// queued, so they continue where they were once there is room.
    fn stop_outdated(&self) {
        let connections = self.config.download_connections();
        let at_once = self.config.downloads_at_once();
        let inner = self.inner.lock().unwrap();
        let running = inner
            .items
            .iter()
            .filter(|item| item.status == Status::Queued)
            .filter_map(|item| inner.active.get(&item.id));
        for (index, active) in running.enumerate() {
            let outdated =
                active.connections != connections && active.progress.phase() != Phase::Checking;
            if index >= at_once || outdated {
                active.stop.send_replace(true);
            }
        }
    }

    pub fn pause(self: &Arc<Self>, ids: &[u64]) {
        let mut inner = self.inner.lock().unwrap();
        let mut changed = false;
        for index in 0..inner.items.len() {
            let id = inner.items[index].id;
            if !ids.contains(&id) || inner.items[index].status != Status::Queued {
                continue;
            }
            inner.items[index].status = Status::Paused;
            if let Some(active) = inner.active.get(&id) {
                active.stop.send_replace(true);
            }
            changed = true;
        }
        if changed {
            self.save(&inner);
        }
        drop(inner);
        self.pump();
    }

    /// Continue paused downloads and try failed ones again.
    pub fn resume(self: &Arc<Self>, ids: &[u64]) {
        {
            let mut inner = self.inner.lock().unwrap();
            let mut changed = false;
            for item in inner.items.iter_mut().filter(|i| ids.contains(&i.id)) {
                if matches!(item.status, Status::Paused | Status::Failed(_)) {
                    item.status = Status::Queued;
                    changed = true;
                }
            }
            if changed {
                self.save(&inner);
            }
        }
        self.pump();
    }

    /// Drop unfinished downloads along with their partial files, and finished ones from the
    /// list only.
    pub fn remove(self: &Arc<Self>, ids: &[u64]) {
        let mut partial = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap();
            let (removed, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.items)
                .into_iter()
                .partition(|item| ids.contains(&item.id));
            inner.items = kept;
            for item in removed {
                match inner.active.get(&item.id) {
                    // The running task deletes its files once it has let go of them.
                    Some(active) => {
                        active.stop.send_replace(true);
                    }
                    None if item.status != Status::Done => partial.push(item),
                    None => {}
                }
            }
            self.save(&inner);
        }
        if !partial.is_empty() {
            self.rt.spawn_blocking(move || {
                partial.iter().for_each(Item::remove_partial);
            });
        }
        self.pump();
    }

    pub fn is_unfinished(&self, id: u64) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .items
            .iter()
            .any(|item| item.id == id && item.status != Status::Done)
    }

    pub fn views(&self) -> Vec<View> {
        let inner = self.inner.lock().unwrap();
        inner
            .items
            .iter()
            .map(|item| {
                let active = inner.active.get(&item.id);
                let state = match (&item.status, active) {
                    (Status::Done, _) => ViewState::Done,
                    (Status::Failed(reason), _) => ViewState::Failed(reason.clone()),
                    (Status::Paused, Some(_)) => ViewState::Pausing,
                    (Status::Paused, None) => ViewState::Paused,
                    (Status::Queued, None) => ViewState::Queued,
                    (Status::Queued, Some(active)) => match active.progress.phase() {
                        Phase::Downloading => ViewState::Downloading,
                        Phase::Waiting => ViewState::Waiting,
                        Phase::Checking => ViewState::Checking(
                            active.progress.checked() as f32 / item.size.max(1) as f32,
                        ),
                    },
                };
                View {
                    id: item.id,
                    name: item.name.clone(),
                    folder: item
                        .rel
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    group: item.group.clone(),
                    size: item.size,
                    done: match active {
                        // Zero until the engine has read the saved state.
                        Some(active) => active.progress.done().max(item.done),
                        None => item.done,
                    }
                    .min(item.size),
                    playable: item.playable,
                    state,
                }
            })
            .collect()
    }

    /// Where the local copy of a file is, if there is one.
    pub fn local_path(&self, id: u64) -> Option<PathBuf> {
        self.library.known_copy(id).or_else(|| {
            let (file, folders) = self.files.find_file(id)?;
            match self.library.lookup(&Wanted::new(&file, &folders)) {
                Lookup::Found(path) => Some(path),
                _ => None,
            }
        })
    }

    /// Delete the local copy of a file and drop it from the list. put.io keeps its copy.
    pub fn delete_local(self: &Arc<Self>, id: u64, path: &Path) -> std::io::Result<()> {
        self.library.delete_copy(path)?;
        self.remove(&[id]);
        Ok(())
    }

    /// Stop everything and wait a moment for the final progress to reach the disk.
    pub fn shutdown_blocking(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.closing = true;
            for active in inner.active.values() {
                active.stop.send_replace(true);
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if self.inner.lock().unwrap().active.is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn link_error(err: ApiError) -> LinkError {
    match err {
        ApiError::Unauthorized => LinkError::SignedOut,
        ApiError::Http(status, _) if status == reqwest::StatusCode::NOT_FOUND => LinkError::Gone,
        ApiError::Http(status, _)
            if status.is_client_error()
                && status != reqwest::StatusCode::TOO_MANY_REQUESTS
                && status != reqwest::StatusCode::REQUEST_TIMEOUT =>
        {
            LinkError::Refused(status.to_string())
        }
        ApiError::Transport(err) => LinkError::Retry(err.without_url().to_string()),
        other => LinkError::Retry(other.to_string()),
    }
}

/// Paths that would collide on a case-insensitive disk.
fn folded(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

/// Move a finished download into place without ever replacing another file.
fn place(item: &Item) -> std::io::Result<PathBuf> {
    let wanted = item.root.join(&item.rel);
    if let Some(dir) = wanted.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut target = wanted.clone();
    let mut n = 1;
    while target.symlink_metadata().is_ok() {
        target = library::numbered(&wanted, n);
        n += 1;
    }
    std::fs::rename(item.part(), &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        rt: Arc<Runtime>,
        config: Arc<ConfigStore>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("library")).unwrap();
            let config = Arc::new(ConfigStore::for_test(dir.path().join("config.json")));
            config.set_library_dir(&dir.path().join("library")).unwrap();
            Self {
                dir,
                rt: Arc::new(Runtime::new().unwrap()),
                config,
            }
        }

        /// Signed out, so nothing starts and no request leaves the machine.
        fn service(&self) -> Arc<DownloadService> {
            DownloadService::load(
                self.dir.path(),
                self.config.clone(),
                PutioClient::new(),
                Arc::new(FilesStore::for_test(self.dir.path().join("files.json"))),
                self.rt.clone(),
            )
            .unwrap()
        }
    }

    fn located(id: u64, name: &str, folder: &str) -> Located {
        let file = PutIoFile {
            id,
            name: name.into(),
            size: 5,
            file_type: "VIDEO".into(),
            crc32: Some(format!("{:08x}", crc32fast::hash(b"hello"))),
            ..Default::default()
        };
        (file, vec![folder.into()])
    }

    fn states(service: &DownloadService) -> Vec<(u64, ViewState)> {
        service
            .views()
            .into_iter()
            .map(|view| (view.id, view.state))
            .collect()
    }

    #[test]
    fn pauses_survive_a_restart_and_the_rest_stays_queued() {
        let f = Fixture::new();
        let service = f.service();
        let files = vec![located(1, "a.mkv", "Show"), located(2, "b.mkv", "Show")];
        let added = service.enqueue(files, None).unwrap();
        assert_eq!(added.queued, 2);
        service.pause(&[1]);
        drop(service);

        let service = f.service();
        assert_eq!(
            states(&service),
            [(1, ViewState::Paused), (2, ViewState::Queued)]
        );
        // Asking for it again is a way of resuming it.
        let again = service
            .enqueue(vec![located(1, "a.mkv", "Show")], None)
            .unwrap();
        assert_eq!(again.queued, 1);
        assert_eq!(states(&service)[0], (1, ViewState::Queued));
    }

    #[test]
    fn changed_settings_only_interrupt_what_they_affect() {
        let f = Fixture::new();
        let service = f.service();
        let files = (1..=3).map(|id| located(id, &format!("{id}.mkv"), "Show"));
        service.enqueue(files.collect(), None).unwrap();
        // Signed out, so stand in for running downloads.
        let run = |phases: [Phase; 3]| {
            let mut inner = service.inner.lock().unwrap();
            let mut stops = Vec::new();
            for (id, phase) in (1..).zip(phases) {
                let (stop, stopped) = watch::channel(false);
                let progress = Arc::new(Progress::default());
                progress.set_phase(phase);
                let connections = f.config.download_connections();
                inner.active.insert(
                    id,
                    Active {
                        stop,
                        progress,
                        connections,
                    },
                );
                stops.push(stopped);
            }
            stops
        };
        let stopped = |stops: &[watch::Receiver<bool>]| -> Vec<bool> {
            stops.iter().map(|stop| *stop.borrow()).collect()
        };

        f.config.set_downloads_at_once(3).unwrap();
        let stops = run([Phase::Downloading; 3]);
        f.config.set_download_speed_limit_mb(5).unwrap();
        service.stop_outdated();
        assert_eq!(stopped(&stops), [false; 3]);
        f.config.set_downloads_at_once(2).unwrap();
        service.stop_outdated();
        assert_eq!(stopped(&stops), [false, false, true]);

        let stops = run([Phase::Checking, Phase::Downloading, Phase::Waiting]);
        f.config.set_downloads_at_once(3).unwrap();
        f.config.set_download_connections(8).unwrap();
        service.stop_outdated();
        assert_eq!(stopped(&stops), [false, true, true]);
        assert_eq!(states(&service).len(), 3);
    }

    #[test]
    fn files_already_in_the_library_are_skipped() {
        let f = Fixture::new();
        let show = f.dir.path().join("library/Show");
        std::fs::create_dir(&show).unwrap();
        std::fs::write(show.join("a.mkv"), b"hello").unwrap();
        // Right place and size, wrong contents.
        std::fs::write(show.join("b.mkv"), b"jello").unwrap();
        let service = f.service();
        let added = service
            .enqueue(
                vec![located(1, "a.mkv", "Show"), located(2, "b.mkv", "Else")],
                None,
            )
            .unwrap();
        // The second one has the same contents as the first.
        assert_eq!(added.on_device, 2);
        assert!(service.views().is_empty());
    }

    #[test]
    fn equal_names_get_their_own_files_and_nothing_is_overwritten() {
        let f = Fixture::new();
        let service = f.service();
        service
            .enqueue(
                vec![located(1, "a.mkv", "Show"), located(2, "A.mkv", "Show")],
                None,
            )
            .unwrap();
        let items = service.inner.lock().unwrap().items.clone();
        assert_eq!(items[1].rel, Path::new("Show/A (1).mkv"));

        let show = f.dir.path().join("library/Show");
        std::fs::create_dir_all(&show).unwrap();
        std::fs::write(show.join("a.mkv"), b"mine").unwrap();
        std::fs::create_dir_all(items[0].part().parent().unwrap()).unwrap();
        std::fs::write(items[0].part(), b"hello").unwrap();
        assert_eq!(place(&items[0]).unwrap(), show.join("a (1).mkv"));
        assert_eq!(std::fs::read(show.join("a.mkv")).unwrap(), b"mine");
    }

    #[test]
    fn removing_deletes_partial_files() {
        let f = Fixture::new();
        let service = f.service();
        service
            .enqueue(vec![located(1, "a.mkv", "Show")], None)
            .unwrap();
        let item = service.inner.lock().unwrap().items[0].clone();
        std::fs::create_dir_all(item.part().parent().unwrap()).unwrap();
        std::fs::write(item.part(), b"he").unwrap();
        service.remove(&[1]);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while item.part().exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!item.part().exists());
        assert!(service.views().is_empty());
    }

    #[test]
    fn needs_a_library_folder() {
        let f = Fixture::new();
        std::fs::remove_dir(f.dir.path().join("library")).unwrap();
        let result = f.service().enqueue(vec![located(1, "a", "b")], None);
        assert!(result.is_err());
    }
}
