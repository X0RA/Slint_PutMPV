use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use tracing::warn;

use crate::putio::watchlist::{self, Entry};
use crate::putio::PutioClient;
use crate::storage::config::ConfigStore;
use crate::storage::watchlist_store::WatchlistStore;

const EDIT_DEBOUNCE: Duration = Duration::from_millis(1500);
const SHUTDOWN_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub enum WatchlistSyncEvent {
    SyncStarted { generation: u64 },
    Synced { generation: u64 },
    SyncError { generation: u64, message: String },
    Unauthorized { generation: u64 },
}

type EventListener = Arc<dyn Fn(WatchlistSyncEvent) + Send + Sync>;

#[derive(Default)]
struct WorkerState {
    running: bool,
    rerun: bool,
    handle: Option<JoinHandle<()>>,
}

struct WorkerGuard {
    state: Arc<Mutex<WorkerState>>,
    syncing: Arc<AtomicBool>,
    armed: bool,
}

impl WorkerGuard {
    fn new(state: Arc<Mutex<WorkerState>>, syncing: Arc<AtomicBool>) -> Self {
        Self {
            state,
            syncing,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if self.armed {
            self.syncing.store(false, Ordering::SeqCst);
            let mut worker = self.state.lock().unwrap();
            worker.running = false;
            worker.rerun = false;
        }
    }
}

#[derive(Clone)]
pub struct WatchlistSyncService {
    store: Arc<RwLock<WatchlistStore>>,
    client: PutioClient,
    config: Arc<ConfigStore>,
    rt: Arc<Runtime>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    folder_id: Arc<Mutex<Option<u64>>>,
    /// Incremented on every local optimistic edit.
    revision: Arc<AtomicU64>,
    /// Incremented on every cache wipe / logout / account switch. Any in-flight
    /// sync whose generation no longer matches is discarded under the store lock.
    generation: Arc<AtomicU64>,
    syncing: Arc<AtomicBool>,
    debounce: Arc<Mutex<Option<AbortHandle>>>,
    worker: Arc<Mutex<WorkerState>>,
    listener: Arc<RwLock<Option<EventListener>>>,
}

impl WatchlistSyncService {
    pub fn new(
        store: Arc<RwLock<WatchlistStore>>,
        client: PutioClient,
        config: Arc<ConfigStore>,
        rt: Arc<Runtime>,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            store,
            client,
            config,
            rt,
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            folder_id: Arc::new(Mutex::new(None)),
            revision: Arc::new(AtomicU64::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            syncing: Arc::new(AtomicBool::new(false)),
            debounce: Arc::new(Mutex::new(None)),
            worker: Arc::new(Mutex::new(WorkerState::default())),
            listener: Arc::new(RwLock::new(None)),
        });
        service.follow_profile_or_warn();
        service
    }

    /// Without a Watch Sync profile the list stays on this device.
    pub fn is_local(&self) -> bool {
        self.config.file_state_sync_profile().0.is_empty()
    }

    /// Points the store at the current Watch Sync profile's list.
    fn follow_profile(&self) -> anyhow::Result<()> {
        let profile = self.config.file_state_sync_profile().0;
        let mut store = self.store.write().unwrap();
        if store.profile() != profile {
            *store = store.for_profile(&profile)?;
            // Drop results still in flight for the previous list.
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn follow_profile_or_warn(&self) {
        if let Err(e) = self.follow_profile() {
            warn!("could not open the profile's watchlist: {e}");
        }
    }

    pub fn set_listener<F>(&self, listener: F)
    where
        F: Fn(WatchlistSyncEvent) + Send + Sync + 'static,
    {
        *self.listener.write().unwrap() = Some(Arc::new(listener));
    }

    fn emit(&self, event: WatchlistSyncEvent) {
        if let Some(listener) = self.listener.read().unwrap().clone() {
            listener(event);
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn visible_entries(&self) -> Vec<Entry> {
        self.follow_profile_or_warn();
        self.store.read().unwrap().visible()
    }

    pub fn is_syncing(&self) -> bool {
        self.syncing.load(Ordering::Relaxed)
    }

    pub fn has_unsynced_changes(&self) -> bool {
        !self.is_local() && self.store.read().unwrap().is_dirty()
    }

    /// Ensure the local store belongs to `token`, wiping if another account's
    /// cache was persisted.
    pub fn ensure_account_for_token(&self, token: &str) -> anyhow::Result<bool> {
        self.follow_profile()?;
        let mut store = self.store.write().unwrap();
        let reset = store.ensure_account(token)?;
        if reset {
            *self.folder_id.lock().unwrap() = None;
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(reset)
    }

    /// Optimistically apply a local add/remove immediately to disk and schedule
    /// a debounced background sync to put.io.
    pub fn apply_optimistic(&self, entry: Entry) -> anyhow::Result<Vec<Entry>> {
        self.follow_profile()?;
        let token = self.config.oauth_token();
        let visible = {
            let mut store = self.store.write().unwrap();
            let visible = store.apply_local_change(entry, &token)?;
            self.revision.fetch_add(1, Ordering::SeqCst);
            visible
        };
        self.schedule_debounced_sync();
        Ok(visible)
    }

    fn schedule_debounced_sync(&self) {
        let mut guard = self.debounce.lock().unwrap();
        if let Some(handle) = guard.take() {
            handle.abort();
        }
        let service = self.clone();
        let handle = self.rt.spawn(async move {
            tokio::time::sleep(EDIT_DEBOUNCE).await;
            service.sync_background();
        });
        *guard = Some(handle.abort_handle());
    }

    /// Trigger an immediate non-blocking background pull+merge(+push if dirty).
    /// Multiple calls while a sync is already running coalesce into at most one
    /// follow-up pass.
    pub fn sync_background(&self) {
        if let Some(handle) = self.debounce.lock().unwrap().take() {
            handle.abort();
        }
        let token = self.config.oauth_token();
        if token.is_empty() || self.is_local() {
            return;
        }
        let mut worker = self.worker.lock().unwrap();
        if worker.running {
            worker.rerun = true;
            return;
        }
        worker.running = true;
        worker.rerun = false;
        let service = self.clone();
        worker.handle = Some(self.rt.spawn(async move {
            service.run_worker().await;
        }));
    }

    async fn run_worker(&self) {
        let mut guard = WorkerGuard::new(self.worker.clone(), self.syncing.clone());
        loop {
            self.run_sync_once().await;
            let should_rerun = {
                let mut worker = self.worker.lock().unwrap();
                if worker.rerun && !self.config.oauth_token().is_empty() {
                    worker.rerun = false;
                    true
                } else {
                    worker.running = false;
                    worker.rerun = false;
                    false
                }
            };
            if !should_rerun {
                guard.disarm();
                return;
            }
        }
    }

    async fn run_sync_once(&self) {
        let _sync_guard = self.sync_lock.lock().await;
        let mut last_started_gen: Option<u64> = None;

        loop {
            self.follow_profile_or_warn();
            let prep = {
                let mut store = self.store.write().unwrap();
                let token = self.config.oauth_token();
                if token.is_empty() || store.profile().is_empty() {
                    Err(None)
                } else {
                    match store.ensure_account(&token) {
                        Ok(reset) => {
                            if reset {
                                *self.folder_id.lock().unwrap() = None;
                                self.generation.fetch_add(1, Ordering::SeqCst);
                                self.revision.fetch_add(1, Ordering::SeqCst);
                            }
                            let folder = *self.folder_id.lock().unwrap();
                            Ok((
                                token,
                                store.profile().to_string(),
                                store.all_entries(),
                                store.is_dirty(),
                                self.revision.load(Ordering::SeqCst),
                                self.generation.load(Ordering::SeqCst),
                                folder,
                            ))
                        }
                        Err(e) => Err(Some((self.generation.load(Ordering::SeqCst), e))),
                    }
                }
            };

            let (
                token,
                profile,
                snapshot_entries,
                push_local,
                snapshot_rev,
                snapshot_gen,
                cached_folder,
            ) = match prep {
                Ok(snapshot) => snapshot,
                Err(None) => {
                    self.syncing.store(false, Ordering::SeqCst);
                    return;
                }
                Err(Some((gen, e))) => {
                    warn!("could not verify watchlist account cache: {e}");
                    self.syncing.store(false, Ordering::SeqCst);
                    self.emit(WatchlistSyncEvent::SyncError {
                        generation: gen,
                        message: format!("Could not verify local watchlist cache: {e}"),
                    });
                    return;
                }
            };

            self.syncing.store(true, Ordering::SeqCst);
            if last_started_gen != Some(snapshot_gen) {
                last_started_gen = Some(snapshot_gen);
                self.emit(WatchlistSyncEvent::SyncStarted {
                    generation: snapshot_gen,
                });
            }

            let can_upload = || {
                self.generation.load(Ordering::SeqCst) == snapshot_gen
                    && self.config.oauth_token() == token
            };

            let result = watchlist::sync_with_local(
                &self.client,
                &token,
                &profile,
                &snapshot_entries,
                push_local,
                cached_folder,
                can_upload,
            )
            .await;

            match result {
                Ok(output) => {
                    let outcome = {
                        let mut store = self.store.write().unwrap();
                        if self.generation.load(Ordering::SeqCst) != snapshot_gen
                            || self.config.oauth_token() != token
                        {
                            // Cache was cleared or user logged out / switched accounts
                            // while this request was in flight: drop response completely.
                            SyncApplyOutcome::Aborted
                        } else {
                            *self.folder_id.lock().unwrap() = output.folder_id;
                            let unchanged = self.revision.load(Ordering::SeqCst) == snapshot_rev;
                            match store.merge_remote(output.all_entries, unchanged, &token) {
                                Ok(_) => {
                                    if !unchanged && store.is_dirty() {
                                        SyncApplyOutcome::NeedsAnotherPass
                                    } else {
                                        SyncApplyOutcome::Done
                                    }
                                }
                                Err(e) => SyncApplyOutcome::PersistFailed(e.to_string()),
                            }
                        }
                    };
                    match outcome {
                        SyncApplyOutcome::Aborted => {
                            self.syncing.store(false, Ordering::SeqCst);
                            return;
                        }
                        SyncApplyOutcome::NeedsAnotherPass => {
                            // Another optimistic edit landed while this sync was in-flight;
                            // push the new delta right away before finishing.
                            continue;
                        }
                        SyncApplyOutcome::Done => {
                            self.syncing.store(false, Ordering::SeqCst);
                            self.emit(WatchlistSyncEvent::Synced {
                                generation: snapshot_gen,
                            });
                            return;
                        }
                        SyncApplyOutcome::PersistFailed(err) => {
                            warn!("could not persist merged watchlist: {err}");
                            self.syncing.store(false, Ordering::SeqCst);
                            self.emit(WatchlistSyncEvent::SyncError {
                                generation: snapshot_gen,
                                message: format!("Could not save synced watchlist locally: {err}"),
                            });
                            return;
                        }
                    }
                }
                Err(e) => {
                    if watchlist::is_unauthorized(&e) {
                        let invalidated_gen = {
                            let mut store = self.store.write().unwrap();
                            if self.generation.load(Ordering::SeqCst) == snapshot_gen
                                && self.config.oauth_token() == token
                            {
                                let _ = self.config.clear_oauth_token();
                                *self.folder_id.lock().unwrap() = None;
                                let next_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                                self.revision.fetch_add(1, Ordering::SeqCst);
                                if let Err(clear_err) = store.clear() {
                                    warn!("could not clear watchlist cache after 401: {clear_err}");
                                }
                                Some(next_gen)
                            } else {
                                None
                            }
                        };
                        self.syncing.store(false, Ordering::SeqCst);
                        if let Some(generation) = invalidated_gen {
                            warn!("watchlist sync returned 401; invalidating session");
                            self.emit(WatchlistSyncEvent::Unauthorized { generation });
                        }
                        return;
                    }

                    if self.generation.load(Ordering::SeqCst) != snapshot_gen
                        || self.config.oauth_token() != token
                    {
                        self.syncing.store(false, Ordering::SeqCst);
                        return;
                    }
                    warn!("watchlist background sync failed: {e}");
                    self.syncing.store(false, Ordering::SeqCst);
                    self.emit(WatchlistSyncEvent::SyncError {
                        generation: snapshot_gen,
                        message: format!("Saved locally — could not sync with put.io: {e}"),
                    });
                    return;
                }
            }
        }
    }

    /// Forgets the current list on this device.
    pub fn clear_local(&self) -> anyhow::Result<()> {
        self.follow_profile()?;
        self.wipe(WatchlistStore::clear)
    }

    /// Forgets every profile's list on this device, as sign-out does.
    pub fn clear_all(&self) -> anyhow::Result<()> {
        self.wipe(WatchlistStore::clear_all)
    }

    fn wipe(&self, clear: fn(&mut WatchlistStore) -> anyhow::Result<()>) -> anyhow::Result<()> {
        if let Some(handle) = self.debounce.lock().unwrap().take() {
            handle.abort();
        }
        {
            let mut worker = self.worker.lock().unwrap();
            worker.rerun = false;
        }
        let mut store = self.store.write().unwrap();
        let res = clear(&mut store);
        if res.is_ok() {
            *self.folder_id.lock().unwrap() = None;
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        res
    }

    pub fn shutdown_blocking(&self) {
        if let Some(handle) = self.debounce.lock().unwrap().take() {
            handle.abort();
        }
        let handle = {
            let mut worker = self.worker.lock().unwrap();
            worker.rerun = false;
            worker.handle.take()
        };
        let service = self.clone();
        self.rt.block_on(async move {
            let deadline = Instant::now() + SHUTDOWN_SYNC_TIMEOUT;
            if let Some(handle) = handle {
                if !handle.is_finished() {
                    let _ = tokio::time::timeout_at(deadline, handle).await;
                } else {
                    let _ = handle.await;
                }
            }
            let dirty = service.store.read().unwrap().is_dirty();
            let token = service.config.oauth_token();
            if !dirty || token.is_empty() || Instant::now() >= deadline {
                return;
            }
            let _ = tokio::time::timeout_at(deadline, service.run_sync_once()).await;
        });
    }
}

enum SyncApplyOutcome {
    Aborted,
    NeedsAnotherPass,
    Done,
    PersistFailed(String),
}
