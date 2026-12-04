use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tracing::warn;

use crate::putio::{self, PutioClient};
use crate::storage::config::ConfigStore;
use crate::storage::file_state::FileStateStore;

const PAUSE_DEBOUNCE: Duration = Duration::from_secs(4);
const SEEK_DEBOUNCE: Duration = Duration::from_secs(2);
const HEARTBEAT: Duration = Duration::from_secs(5 * 60);
const DIRTY_POSITION_DELTA: f64 = 0.5;

type RefreshNotifier = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct WatchSyncService {
    store: Arc<RwLock<FileStateStore>>,
    client: PutioClient,
    config: Arc<ConfigStore>,
    rt: Arc<Runtime>,
    session: Arc<Mutex<Option<WatchSession>>>,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    refresh_notifier: Arc<RwLock<Option<RefreshNotifier>>>,
    worker: Arc<Mutex<Worker>>,
    save_lock: Arc<Mutex<()>>,
    initial_pull: Arc<(Mutex<bool>, Condvar)>,
    sync_in_flight: Arc<AtomicBool>,
    pending_sync: Arc<AtomicBool>,
    local_dirty: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
}

#[derive(Default)]
struct Worker {
    stopping: bool,
    handle: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Debug)]
struct WatchSession {
    generation: u64,
    revision: u64,
    file_id: u64,
    duration: f64,
    current_position: f64,
    last_pushed_position: f64,
    last_pushed_at: Instant,
    pending_pause_at: Option<Instant>,
    pending_seek_at: Option<Instant>,
    paused: bool,
    finished: bool,
    dirty: bool,
}

impl WatchSyncService {
    pub fn new(
        store: Arc<RwLock<FileStateStore>>,
        client: PutioClient,
        config: Arc<ConfigStore>,
        rt: Arc<Runtime>,
    ) -> Arc<Self> {
        let service = Arc::new(Self {
            store,
            client,
            config,
            rt,
            session: Arc::new(Mutex::new(None)),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            refresh_notifier: Arc::new(RwLock::new(None)),
            worker: Default::default(),
            save_lock: Arc::new(Mutex::new(())),
            initial_pull: Arc::new((Mutex::new(true), Condvar::new())),
            sync_in_flight: Default::default(),
            pending_sync: Default::default(),
            local_dirty: Default::default(),
            generation: Default::default(),
        });
        service.start_scheduler();
        service
    }

    pub fn set_refresh_notifier<F>(&self, notifier: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        *self.refresh_notifier.write().unwrap() = Some(Arc::new(notifier));
    }

    fn notify_refresh(&self) {
        let notifier = self.refresh_notifier.read().unwrap().clone();
        if let Some(notifier) = notifier {
            notifier();
        }
    }

    /// Run the full sync_profile dance against the currently-configured profile,
    /// holding sync_lock and merging the result back into the live store so
    /// concurrent writes (playback positions, mark-watched) survive.
    pub async fn sync_now(&self) -> anyhow::Result<()> {
        self.synchronize(None).await.map(|_| ())
    }

    pub async fn use_profile(&self, name: &str) -> anyhow::Result<String> {
        self.synchronize(Some(name.trim())).await
    }

    pub fn clear_account(&self) -> anyhow::Result<()> {
        let mut session = self.session.lock().unwrap();
        *session = None;
        let _io = self.save_lock.lock().unwrap();
        let mut live = self.store.write().unwrap();
        let credentials = self.config.clear_oauth_token();
        let state = live.ensure_account("");
        if state.is_ok() {
            self.local_dirty.store(false, Ordering::Release);
        }
        credentials?;
        state?;
        Ok(())
    }

    pub fn clear_played(&self) -> anyhow::Result<bool> {
        let _io = self.save_lock.lock().unwrap();
        let mut live = self.store.write().unwrap();
        let changed = live.clear_played();
        live.save()?;
        self.local_dirty.store(false, Ordering::Release);
        Ok(changed)
    }

    pub fn ensure_account(&self, token: &str) -> anyhow::Result<bool> {
        let _io = self.save_lock.lock().unwrap();
        let mut live = self.store.write().unwrap();
        anyhow::ensure!(self.config.oauth_token() == token, "sign-in changed");
        if !token.is_empty() && live.belongs_to(token) {
            return Ok(false);
        }
        let switched = live.switching_accounts(token);
        if switched {
            self.config.clear_file_state_sync_profile()?;
        }
        live.ensure_account(token)?;
        self.local_dirty.store(false, Ordering::Release);
        Ok(switched)
    }

    async fn synchronize(&self, name: Option<&str>) -> anyhow::Result<String> {
        let token = self.config.oauth_token();
        anyhow::ensure!(!token.is_empty(), "sign in before syncing watched state");
        let _guard = self.sync_lock.lock().await;
        self.ensure_account(&token)?;
        let configured = self.config.file_state_sync_profile().0;
        let slug = match name {
            Some(name) => putio::sync::slugify(name)?,
            None => configured.clone(),
        };
        anyhow::ensure!(!slug.is_empty(), "no sync profile selected");
        let (stamp, entries) = {
            let session = self.session.lock().unwrap();
            let live = self.store.read().unwrap();
            anyhow::ensure!(live.belongs_to(&token), "sign-in changed");
            (
                session.as_ref().map(|s| (s.generation, s.revision)),
                live.entries().clone(),
            )
        };
        let remote =
            putio::sync::sync_profile(&self.client, &token, entries, &slug, name.is_some()).await?;
        let changed = {
            let mut live = self.store.write().unwrap();
            anyhow::ensure!(
                live.belongs_to(&token)
                    && self.config.oauth_token() == token
                    && self.config.file_state_sync_profile().0 == configured,
                "sync context changed"
            );
            if let Some(name) = name {
                self.config.set_file_state_sync_profile(&slug, name)?;
            }
            let changed = live.merge(&remote);
            if changed {
                self.local_dirty.store(true, Ordering::Release);
            }
            changed
        };
        self.save_dirty_detached()?;
        if changed {
            self.notify_refresh();
        }
        if let Some(session) = self.session.lock().unwrap().as_mut() {
            session.acknowledge(stamp);
        }
        Ok(slug)
    }

    pub fn begin_initial_pull(&self) {
        if self.config.file_state_sync_profile().0.is_empty() {
            return;
        }
        let (lock, _) = &*self.initial_pull;
        *lock.lock().unwrap() = false;
    }

    pub fn finish_initial_pull(&self) {
        let (lock, cvar) = &*self.initial_pull;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    /// Wait briefly for a startup remote pull before starting playback on cached
    /// Files, so stale local progress cannot overwrite newer remote progress.
    pub fn wait_for_initial_pull(&self, timeout: Duration) {
        let (lock, cvar) = &*self.initial_pull;
        let ready = lock.lock().unwrap();
        if *ready {
            return;
        }
        let _ = cvar.wait_timeout_while(ready, timeout, |done| !*done);
    }

    pub fn resume_position(&self, file_id: u64, duration_hint: f64) -> Option<f64> {
        let duration = finite_nonnegative(duration_hint);
        let saved = self
            .store
            .read()
            .unwrap()
            .entries()
            .get(&file_id.to_string())
            .copied();
        let position = saved.map(|entry| entry.position_secs).unwrap_or(0.0);
        let saved_duration = saved.map(|entry| entry.duration_secs).unwrap_or(0.0);
        let resume_duration = if duration > 0.0 {
            duration
        } else {
            saved_duration
        };
        if resume_duration > 0.0 && position >= 30.0 && position < resume_duration - 30.0 {
            Some(position)
        } else {
            None
        }
    }

    fn save_dirty_detached(&self) -> anyhow::Result<()> {
        let _io = self.save_lock.lock().unwrap();
        if !self.local_dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let (path, account_hash, entries) = {
            let live = self.store.read().unwrap();
            (live.path(), live.account_hash(), live.entries().clone())
        };
        if let Err(err) = FileStateStore::save_snapshot(&path, &account_hash, &entries) {
            self.local_dirty.store(true, Ordering::Release);
            return Err(err);
        }
        Ok(())
    }

    fn checkpoint(&self) {
        if self.local_dirty.load(Ordering::Acquire) {
            if let Err(err) = self.save_dirty_detached() {
                warn!("could not checkpoint watch state: {err}");
            }
        }
    }

    pub fn start_session(&self, file_id: u64, duration_hint: f64) -> Option<f64> {
        self.checkpoint();
        self.flush_background();
        let duration = finite_nonnegative(duration_hint);
        let saved = self
            .store
            .read()
            .unwrap()
            .entries()
            .get(&file_id.to_string())
            .copied();
        let position = saved.map(|entry| entry.position_secs).unwrap_or(0.0);
        let saved_duration = saved.map(|entry| entry.duration_secs).unwrap_or(0.0);
        let resume_duration = if duration > 0.0 {
            duration
        } else {
            saved_duration
        };
        *self.session.lock().unwrap() = Some(WatchSession {
            generation: self.generation.fetch_add(1, Ordering::Relaxed),
            revision: 0,
            file_id,
            duration: resume_duration,
            current_position: position,
            last_pushed_position: position,
            last_pushed_at: Instant::now(),
            pending_pause_at: None,
            pending_seek_at: None,
            paused: false,
            finished: false,
            dirty: false,
        });
        if resume_duration > 0.0 && position >= 30.0 && position < resume_duration - 30.0 {
            Some(position)
        } else {
            None
        }
    }

    pub fn on_position(&self, position: f64, duration: f64) {
        let mut session = self.session.lock().unwrap();
        let Some(session) = session.as_mut() else {
            return;
        };
        let position = finite_nonnegative(position);
        if duration.is_finite() && duration > 0.0 {
            session.duration = duration;
        }
        session.current_position = position;
        session.revision += 1;
        session.dirty |= (position - session.last_pushed_position).abs() > DIRTY_POSITION_DELTA;
        let mut live = self.store.write().unwrap();
        live.update_position(session.file_id, position, session.duration);
        self.local_dirty.store(true, Ordering::Release);
    }

    pub fn on_duration(&self, duration: f64) {
        let mut session = self.session.lock().unwrap();
        if let Some(session) = session.as_mut() {
            let duration = finite_nonnegative(duration);
            if duration > 0.0 {
                session.duration = duration;
            }
        }
    }

    pub fn on_pause(&self, paused: bool) {
        if paused {
            self.checkpoint();
        }
        let mut session = self.session.lock().unwrap();
        if let Some(session) = session.as_mut() {
            session.paused = paused;
            if paused {
                session.pending_pause_at = Some(Instant::now() + PAUSE_DEBOUNCE);
            } else {
                session.pending_pause_at = None;
            }
        }
    }

    pub fn on_seek(&self) {
        let mut session = self.session.lock().unwrap();
        if let Some(session) = session.as_mut() {
            session.pending_seek_at = Some(Instant::now() + SEEK_DEBOUNCE);
            session.revision += 1;
            session.dirty = true;
        }
    }

    pub fn on_eof(&self) {
        {
            let mut session = self.session.lock().unwrap();
            let Some(session) = session.as_mut() else {
                return;
            };
            session.finished = true;
            session.revision += 1;
            session.dirty = true;
            let file_id = session.file_id;
            let mut store = self.store.write().unwrap();
            store.set_watched(file_id, true);
            self.local_dirty.store(true, Ordering::Release);
        }
        self.checkpoint();
        self.flush_background();
    }

    pub fn on_session_end(&self) {
        let dirty = self.session.lock().unwrap().take().is_some_and(|s| s.dirty);
        self.checkpoint();
        if dirty {
            self.flush_background();
        }
    }

    pub fn shutdown_blocking(&self) {
        self.checkpoint();
        let handle = {
            let mut worker = self.worker.lock().unwrap();
            worker.stopping = true;
            worker.handle.take()
        };
        let dirty = self
            .session
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.dirty);
        let abort = handle.as_ref().map(|task| task.abort_handle());
        self.rt.block_on(async {
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                if let Some(handle) = handle {
                    let _ = handle.await;
                }
                let needs_sync = dirty || self.pending_sync.load(Ordering::SeqCst);
                if needs_sync && !self.config.file_state_sync_profile().0.is_empty() {
                    self.pending_sync.store(false, Ordering::Release);
                    self.sync_now().await?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await;
            if result.is_err() {
                if let Some(abort) = abort {
                    abort.abort();
                }
            }
            if !matches!(result, Ok(Ok(()))) {
                warn!("watch sync shutdown incomplete: {result:?}");
            }
        });
    }

    pub fn mark_watched(&self, file_id: u64, watched: bool) {
        {
            let mut session = self.session.lock().unwrap();
            let mut store = self.store.write().unwrap();
            store.set_watched(file_id, watched);
            if let Some(session) = session.as_mut().filter(|s| s.file_id == file_id) {
                session.revision += 1;
                session.dirty = true;
                if !watched {
                    session.current_position = 0.0;
                }
            }
            self.local_dirty.store(true, Ordering::Release);
        }
        self.checkpoint();
        self.flush_background();
    }

    fn start_scheduler(self: &Arc<Self>) {
        let service = self.clone();
        self.rt.spawn(async move {
            let mut checkpoint = Instant::now();
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                if service.worker.lock().unwrap().stopping {
                    break;
                }
                if checkpoint.elapsed() >= Duration::from_secs(10) {
                    service.checkpoint();
                    checkpoint = Instant::now();
                }
                service.tick();
            }
        });
    }

    fn tick(&self) {
        let should_flush = {
            let now = Instant::now();
            let mut session = self.session.lock().unwrap();
            let Some(session) = session.as_mut() else {
                return;
            };
            let pause_due = session.pending_pause_at.is_some_and(|at| at <= now);
            let seek_due = session.pending_seek_at.is_some_and(|at| at <= now);
            let heartbeat_due = !session.paused
                && session.dirty
                && now.duration_since(session.last_pushed_at) >= HEARTBEAT;
            if pause_due {
                session.pending_pause_at = None;
            }
            if seek_due {
                session.pending_seek_at = None;
            }
            if heartbeat_due {
                session.last_pushed_at = now;
            }
            pause_due || seek_due || heartbeat_due
        };
        if should_flush {
            self.checkpoint();
            self.flush_background();
        }
    }

    fn flush_background(&self) {
        if self.config.file_state_sync_profile().0.is_empty() {
            return;
        }
        self.pending_sync.store(true, Ordering::SeqCst);
        if self.sync_in_flight.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut worker = self.worker.lock().unwrap();
        if worker.stopping {
            self.sync_in_flight.store(false, Ordering::SeqCst);
            return;
        }
        let service = self.clone();
        worker.handle = Some(self.rt.spawn(async move {
            loop {
                service.pending_sync.store(false, Ordering::Release);
                if let Err(err) = service.sync_now().await {
                    warn!("could not sync watched state: {err}");
                }
                service.sync_in_flight.store(false, Ordering::SeqCst);
                // A trigger racing with this handoff either starts its own worker
                // or leaves its request for this one to service.
                if !service.pending_sync.load(Ordering::SeqCst)
                    || service.sync_in_flight.swap(true, Ordering::SeqCst)
                {
                    break;
                }
            }
        }));
    }
}

impl WatchSession {
    fn acknowledge(&mut self, stamp: Option<(u64, u64)>) {
        if stamp == Some((self.generation, self.revision)) {
            self.last_pushed_at = Instant::now();
            self.last_pushed_position = self.current_position;
            self.dirty = false;
        }
    }
}

fn finite_nonnegative(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_ack_keeps_new_progress_dirty() {
        let mut session = WatchSession {
            generation: 2,
            revision: 4,
            file_id: 1,
            duration: 100.,
            current_position: 20.,
            last_pushed_position: 0.,
            last_pushed_at: Instant::now(),
            pending_pause_at: None,
            pending_seek_at: None,
            paused: false,
            finished: false,
            dirty: true,
        };
        for stamp in [(1, 4), (2, 3)] {
            session.acknowledge(Some(stamp));
            assert!(session.dirty);
            assert_eq!(session.last_pushed_position, 0.);
        }
        session.acknowledge(Some((2, 4)));
        assert!(!session.dirty);
    }
}
