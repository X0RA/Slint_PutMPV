//! Downloads one put.io file over several connections and survives anything short of losing
//! the disk: dropped connections, sleep, expired links, crashes and power cuts.
//!
//! The file is split into fixed pieces. Workers write bytes straight into the `.part` file and
//! note how far each piece got; a periodic commit first flushes the data to disk and only then
//! saves those notes, so the saved state never claims bytes that a power cut could lose.

use std::collections::VecDeque;
use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;
use tracing::{debug, warn};

const STATE_VERSION: u32 = 1;
const WRITE_CHUNK: usize = 1024 * 1024;
/// Answers that make no sense (or refusals with a fresh link) tolerated in a row.
const MAX_REFUSALS: u32 = 8;
/// Rounds of repairing pieces that read back differently from what was written.
const MAX_REPAIRS: u32 = 3;

#[derive(Debug)]
pub enum LinkError {
    SignedOut,
    /// The file is no longer on put.io.
    Gone,
    /// Anything that can get better by itself.
    Retry(String),
    /// put.io said no, for a reason that waiting will not change.
    Refused(String),
}

pub type LinkFuture = Pin<Box<dyn Future<Output = Result<String, LinkError>> + Send>>;
/// Asks put.io for a fresh download link.
pub type LinkFn = Arc<dyn Fn() -> LinkFuture + Send + Sync>;

/// Keeps everything that shares it below a number of bytes per second.
#[derive(Debug, Default)]
pub struct Limiter {
    /// Zero for no limit.
    per_second: AtomicU64,
    next: Mutex<Option<Instant>>,
}

impl Limiter {
    pub fn set(&self, bytes_per_second: u64) {
        self.per_second.store(bytes_per_second, Ordering::Relaxed);
    }

    /// Wait until `bytes` more fit the limit.
    async fn take(&self, bytes: usize) {
        let per_second = self.per_second.load(Ordering::Relaxed);
        if per_second == 0 {
            return;
        }
        let wait = {
            let mut next = self.next.lock().unwrap();
            let now = Instant::now();
            // Timers wake up a little late; what they missed may be caught up on.
            let earliest = now.checked_sub(Duration::from_millis(100)).unwrap_or(now);
            let at = next.map_or(now, |next| next.max(earliest));
            *next = Some(at + Duration::from_secs_f64(bytes as f64 / per_second as f64));
            at.saturating_duration_since(now)
        };
        tokio::time::sleep(wait).await;
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub connections: usize,
    pub limiter: Arc<Limiter>,
    pub piece_size: u64,
    pub commit_every: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            connections: 4,
            limiter: Arc::default(),
            piece_size: 16 * 1024 * 1024,
            commit_every: Duration::from_secs(2),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
        }
    }
}

pub struct Job {
    pub part: PathBuf,
    pub state: PathBuf,
    pub size: u64,
    pub crc32: Option<u32>,
    pub link: LinkFn,
    pub options: Options,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The `.part` file holds the whole, checked file.
    Complete {
        crc32: u32,
    },
    Stopped,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Failure {
    #[error("You are signed out of put.io")]
    SignedOut,
    #[error("This file is no longer on put.io")]
    Gone,
    #[error("The disk is full")]
    DiskFull,
    #[error("Could not write to the library folder: {0}")]
    Io(String),
    #[error("The file changed on put.io while it was downloading")]
    Changed,
    #[error("The downloaded file does not match put.io's checksum")]
    Corrupt,
    #[error("put.io refused the download: {0}")]
    Refused(String),
}

impl From<std::io::Error> for Failure {
    fn from(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => Self::DiskFull,
            _ => Self::Io(err.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Downloading,
    Waiting,
    Checking,
}

/// Live numbers for the UI.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicU64,
    checked: AtomicU64,
    phase: AtomicU8,
}

impl Progress {
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn checked(&self) -> u64 {
        self.checked.load(Ordering::Relaxed)
    }

    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            1 => Phase::Waiting,
            2 => Phase::Checking,
            _ => Phase::Downloading,
        }
    }

    /// Returns whether the phase changed.
    pub fn set_phase(&self, phase: Phase) -> bool {
        let value = match phase {
            Phase::Downloading => 0,
            Phase::Waiting => 1,
            Phase::Checking => 2,
        };
        self.phase.swap(value, Ordering::Relaxed) != value
    }
}

/// Bytes written so far in one piece, and their CRC32.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Piece {
    done: u64,
    crc: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    version: u32,
    size: u64,
    crc32: Option<u32>,
    piece_size: u64,
    pieces: Vec<Piece>,
}

impl Saved {
    fn read(path: &Path) -> Option<Self> {
        let saved: Self = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let plausible = saved.version == STATE_VERSION
            && saved.piece_size > 0
            && saved.pieces.len() as u64 == saved.size.div_ceil(saved.piece_size)
            && saved
                .pieces
                .iter()
                .enumerate()
                .all(|(i, p)| p.done <= piece_len(saved.size, saved.piece_size, i));
        plausible.then_some(saved)
    }
}

/// How much of an unfinished download is already on disk.
pub fn saved_bytes(state: &Path) -> u64 {
    Saved::read(state).map_or(0, |s| s.pieces.iter().map(|p| p.done).sum())
}

fn piece_len(size: u64, piece_size: u64, index: usize) -> u64 {
    size.saturating_sub(index as u64 * piece_size)
        .min(piece_size)
}

pub fn http_client(read_timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("PutMPV/1.0")
        // Over HTTP/2 all "connections" would share a single one.
        .http1_only()
        .no_gzip()
        .connect_timeout(Duration::from_secs(10))
        // A connection that died while the computer slept never reports an error by itself.
        .read_timeout(read_timeout)
        .build()
}

#[cfg(unix)]
fn write_at(file: &File, bytes: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, offset)
}

#[cfg(windows)]
fn write_at(file: &File, mut bytes: &[u8], mut offset: u64) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_write(file, bytes, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
        offset += n as u64;
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, Failure> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => Ok(result?),
        Err(err) => Err(Failure::Io(err.to_string())),
    }
}

/// Why one request did not finish its piece.
enum Attempt {
    Fatal(Failure),
    /// No connection, a dropped one, or an overloaded server. Retried for as long as it takes.
    Network {
        reason: String,
        wait: Option<Duration>,
    },
    /// The server answered with something unusable, for example because the link expired.
    Refused(String),
}

impl From<Failure> for Attempt {
    fn from(failure: Failure) -> Self {
        Self::Fatal(failure)
    }
}

struct Link {
    generation: u64,
    url: Option<String>,
}

struct Shared {
    client: reqwest::Client,
    file: Arc<File>,
    size: u64,
    piece_size: u64,
    options: Options,
    link_fn: LinkFn,
    link: tokio::sync::Mutex<Link>,
    pieces: Mutex<Vec<Piece>>,
    queue: Mutex<VecDeque<usize>>,
    progress: Arc<Progress>,
    last_data: Mutex<Option<Instant>>,
    back_online: Notify,
}

impl Shared {
    async fn link(&self) -> Result<(u64, String), Attempt> {
        let mut link = self.link.lock().await;
        if let Some(url) = &link.url {
            return Ok((link.generation, url.clone()));
        }
        match (self.link_fn)().await {
            Ok(url) => {
                link.generation += 1;
                link.url = Some(url.clone());
                Ok((link.generation, url))
            }
            Err(LinkError::SignedOut) => Err(Failure::SignedOut.into()),
            Err(LinkError::Gone) => Err(Failure::Gone.into()),
            Err(LinkError::Refused(reason)) => Err(Attempt::Refused(reason)),
            Err(LinkError::Retry(reason)) => Err(Attempt::Network { reason, wait: None }),
        }
    }

    /// Drop a link that stopped working, unless another worker already replaced it.
    async fn expire_link(&self, generation: u64) {
        let mut link = self.link.lock().await;
        if link.generation == generation {
            link.url = None;
        }
    }

    async fn write(&self, index: usize, bytes: Vec<u8>) -> Result<(), Failure> {
        if bytes.is_empty() {
            return Ok(());
        }
        let piece = self.pieces.lock().unwrap()[index];
        let offset = index as u64 * self.piece_size + piece.done;
        let file = self.file.clone();
        let written = bytes.len() as u64;
        let crc = blocking(move || {
            write_at(&file, &bytes, offset)?;
            let mut hasher = crc32fast::Hasher::new_with_initial_len(piece.crc, piece.done);
            hasher.update(&bytes);
            Ok(hasher.finalize())
        })
        .await?;
        self.pieces.lock().unwrap()[index] = Piece {
            done: piece.done + written,
            crc,
        };
        self.progress.done.fetch_add(written, Ordering::Relaxed);
        *self.last_data.lock().unwrap() = Some(Instant::now());
        if self.progress.set_phase(Phase::Downloading) {
            self.back_online.notify_waiters();
        }
        Ok(())
    }

    /// Request the rest of a piece and write it.
    async fn fetch(&self, index: usize) -> Result<(), Attempt> {
        let done = self.pieces.lock().unwrap()[index].done;
        let start = index as u64 * self.piece_size + done;
        let mut remaining = piece_len(self.size, self.piece_size, index) - done;
        if remaining == 0 {
            return Ok(());
        }
        let end = start + remaining - 1;
        let (generation, url) = self.link().await?;
        // The URL carries an access token, so errors must never print it.
        let network = |err: reqwest::Error| Attempt::Network {
            reason: err.without_url().to_string(),
            wait: None,
        };
        let mut response = self
            .client
            .get(&url)
            .header("Range", format!("bytes={start}-{end}"))
            .header("Accept-Encoding", "identity")
            .send()
            .await
            .map_err(network)?;

        let status = response.status();
        if status != StatusCode::PARTIAL_CONTENT {
            if status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::REQUEST_TIMEOUT
                || status.is_server_error()
            {
                let wait = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse().ok())
                    .map(|secs: u64| Duration::from_secs(secs.min(300)));
                return Err(Attempt::Network {
                    reason: status.to_string(),
                    wait,
                });
            }
            self.expire_link(generation).await;
            return Err(Attempt::Refused(status.to_string()));
        }
        let range = response
            .headers()
            .get("Content-Range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        match range {
            Some((from, total)) if from == start => {
                if total.is_some_and(|total| total != self.size) {
                    return Err(Failure::Changed.into());
                }
            }
            _ => {
                self.expire_link(generation).await;
                return Err(Attempt::Refused("unexpected byte range".into()));
            }
        }

        let mut buffer = Vec::with_capacity(WRITE_CHUNK);
        while remaining > 0 {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    self.options.limiter.take(chunk.len()).await;
                    let take = (chunk.len() as u64).min(remaining) as usize;
                    buffer.extend_from_slice(&chunk[..take]);
                    remaining -= take as u64;
                    if buffer.len() >= WRITE_CHUNK {
                        let full = std::mem::replace(&mut buffer, Vec::with_capacity(WRITE_CHUNK));
                        self.write(index, full).await?;
                    }
                }
                // Keep what arrived before the connection dropped.
                Ok(None) => {
                    self.write(index, buffer).await?;
                    return Err(Attempt::Network {
                        reason: "connection closed early".into(),
                        wait: None,
                    });
                }
                Err(err) => {
                    self.write(index, buffer).await?;
                    return Err(network(err));
                }
            }
        }
        self.write(index, buffer).await?;
        Ok(())
    }

    async fn work(self: Arc<Self>) -> Result<(), Failure> {
        let mut failures = 0u32;
        let mut refusals = 0u32;
        loop {
            let next = self.queue.lock().unwrap().pop_front();
            let Some(index) = next else { return Ok(()) };
            loop {
                let before = self.pieces.lock().unwrap()[index].done;
                let result = self.fetch(index).await;
                if self.pieces.lock().unwrap()[index].done > before {
                    failures = 0;
                    refusals = 0;
                }
                let wait = match result {
                    Ok(()) => break,
                    Err(Attempt::Fatal(failure)) => return Err(failure),
                    Err(Attempt::Refused(reason)) => {
                        refusals += 1;
                        debug!("download request refused ({refusals}): {reason}");
                        if refusals >= MAX_REFUSALS {
                            return Err(Failure::Refused(reason));
                        }
                        // The usual cause is an expired link, which has just been dropped.
                        if refusals == 1 {
                            continue;
                        }
                        self.backoff(refusals)
                    }
                    Err(Attempt::Network { reason, wait }) => {
                        failures += 1;
                        debug!("download connection failed ({failures}): {reason}");
                        wait.unwrap_or_else(|| self.backoff(failures))
                    }
                };
                let quiet = self
                    .last_data
                    .lock()
                    .unwrap()
                    .is_none_or(|at| at.elapsed() > Duration::from_secs(3));
                if quiet {
                    self.progress.set_phase(Phase::Waiting);
                }
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    // Another connection got through, so there is no point in waiting longer.
                    _ = self.back_online.notified() => {}
                }
            }
        }
    }

    fn backoff(&self, failures: u32) -> Duration {
        self.options
            .backoff_base
            .saturating_mul(1 << (failures - 1).min(10))
            .min(self.options.backoff_max)
    }
}

/// `bytes 0-99/1234` → `(0, Some(1234))`.
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, _) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, total.trim().parse().ok()))
}

/// Flush written data to disk, then record it.
async fn commit(shared: &Shared, job: &Job) -> Result<(), Failure> {
    // Taken before the flush: everything in here has been handed to the OS already.
    let pieces = shared.pieces.lock().unwrap().clone();
    let saved = Saved {
        version: STATE_VERSION,
        size: job.size,
        crc32: job.crc32,
        piece_size: shared.piece_size,
        pieces,
    };
    let file = shared.file.clone();
    let path = job.state.clone();
    blocking(move || {
        file.sync_data()?;
        crate::storage::write_atomic_compact(&path, &saved).map_err(|err| {
            match err.downcast::<std::io::Error>() {
                Ok(io) => io,
                Err(other) => std::io::Error::other(other),
            }
        })
    })
    .await
}

struct Check {
    bad: Vec<usize>,
    crc32: u32,
}

/// Read the whole file back and compare every piece with what was received.
fn check(
    path: &Path,
    size: u64,
    piece_size: u64,
    pieces: &[Piece],
    progress: &Progress,
    cancel: &AtomicBool,
) -> std::io::Result<Option<Check>> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; WRITE_CHUNK];
    let mut total = crc32fast::Hasher::new();
    let mut bad = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        let mut left = piece_len(size, piece_size, index);
        let mut hasher = crc32fast::Hasher::new();
        while left > 0 {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let take = left.min(WRITE_CHUNK as u64) as usize;
            file.read_exact(&mut buffer[..take])?;
            hasher.update(&buffer[..take]);
            left -= take as u64;
            progress.checked.fetch_add(take as u64, Ordering::Relaxed);
        }
        if hasher.clone().finalize() != piece.crc {
            bad.push(index);
        }
        total.combine(&hasher);
    }
    Ok(Some(Check {
        bad,
        crc32: total.finalize(),
    }))
}

async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    // A dropped sender means the app is going away.
    let _ = stop.wait_for(|stop| *stop).await;
}

/// Run (or continue) a download until it is complete, stopped, or cannot go on.
pub async fn run(
    client: reqwest::Client,
    job: Job,
    progress: Arc<Progress>,
    mut stop: watch::Receiver<bool>,
) -> Result<Outcome, Failure> {
    let (file, piece_size, pieces) = {
        let (part, state) = (job.part.clone(), job.state.clone());
        let (size, crc32) = (job.size, job.crc32);
        let piece_size = job.options.piece_size;
        blocking(move || {
            if let Some(dir) = part.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let saved = Saved::read(&state).filter(|s| {
                s.size == size
                    && s.crc32 == crc32
                    && std::fs::metadata(&part).is_ok_and(|m| m.len() == size)
            });
            let file = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&part)?;
            Ok(match saved {
                Some(saved) => (file, saved.piece_size, saved.pieces),
                None => {
                    file.set_len(0)?;
                    file.set_len(size)?;
                    let count = size.div_ceil(piece_size) as usize;
                    (file, piece_size, vec![Piece::default(); count])
                }
            })
        })
        .await?
    };

    let done: u64 = pieces.iter().map(|p| p.done).sum();
    progress.done.store(done, Ordering::Relaxed);
    let shared = Arc::new(Shared {
        client,
        file: Arc::new(file),
        size: job.size,
        piece_size,
        options: job.options.clone(),
        link_fn: job.link.clone(),
        link: tokio::sync::Mutex::new(Link {
            generation: 0,
            url: None,
        }),
        pieces: Mutex::new(pieces),
        queue: Mutex::default(),
        progress: progress.clone(),
        last_data: Mutex::new(None),
        back_online: Notify::new(),
    });

    let mut repairs = 0;
    let mut restarted = false;
    loop {
        if transfer(&shared, &job, &mut stop).await? == Transfer::Stopped {
            return Ok(Outcome::Stopped);
        }

        progress.checked.store(0, Ordering::Relaxed);
        progress.set_phase(Phase::Checking);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut checking = {
            let (path, size) = (job.part.clone(), job.size);
            let pieces = shared.pieces.lock().unwrap().clone();
            let (progress, cancel) = (progress.clone(), cancel.clone());
            Box::pin(blocking(move || {
                check(&path, size, piece_size, &pieces, &progress, &cancel)
            }))
        };
        let checked = tokio::select! {
            checked = &mut checking => checked?,
            _ = stop_requested(&mut stop) => {
                cancel.store(true, Ordering::Relaxed);
                let _ = checking.await;
                None
            }
        };
        let Some(checked) = checked else {
            return Ok(Outcome::Stopped);
        };

        let redo: Vec<usize> = if !checked.bad.is_empty() {
            repairs += 1;
            if repairs > MAX_REPAIRS {
                return Err(Failure::Corrupt);
            }
            warn!(
                "{} damaged pieces, downloading them again",
                checked.bad.len()
            );
            checked.bad
        } else if job.crc32.is_some_and(|expected| expected != checked.crc32) {
            // Every piece is what the server sent, so there is no telling which one is wrong.
            if restarted {
                return Err(Failure::Corrupt);
            }
            restarted = true;
            warn!("checksum mismatch, downloading the file again");
            (0..shared.pieces.lock().unwrap().len()).collect()
        } else {
            return Ok(Outcome::Complete {
                crc32: checked.crc32,
            });
        };
        {
            let mut pieces = shared.pieces.lock().unwrap();
            for index in redo {
                pieces[index] = Piece::default();
            }
            let done = pieces.iter().map(|p| p.done).sum();
            progress.done.store(done, Ordering::Relaxed);
        }
        progress.set_phase(Phase::Downloading);
    }
}

#[derive(PartialEq, Eq)]
enum Transfer {
    Finished,
    Stopped,
}

/// Fetch every unfinished piece, committing progress along the way.
async fn transfer(
    shared: &Arc<Shared>,
    job: &Job,
    stop: &mut watch::Receiver<bool>,
) -> Result<Transfer, Failure> {
    *shared.queue.lock().unwrap() = {
        let pieces = shared.pieces.lock().unwrap();
        (0..pieces.len())
            .filter(|i| pieces[*i].done < piece_len(job.size, shared.piece_size, *i))
            .collect()
    };
    let mut workers = JoinSet::new();
    for _ in 0..job.options.connections.max(1) {
        workers.spawn(shared.clone().work());
    }
    let mut ticks = tokio::time::interval(job.options.commit_every);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut committed = u64::MAX;
    let result = loop {
        tokio::select! {
            biased;
            _ = stop_requested(stop) => break Ok(Transfer::Stopped),
            joined = workers.join_next() => match joined {
                None => break Ok(Transfer::Finished),
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(failure))) => break Err(failure),
                Some(Err(err)) => break Err(Failure::Io(err.to_string())),
            },
            _ = ticks.tick() => {
                let done = shared.progress.done();
                if done != committed {
                    if let Err(failure) = commit(shared, job).await {
                        break Err(failure);
                    }
                    committed = done;
                }
            }
        }
    };
    workers.shutdown().await;
    let saved = commit(shared, job).await;
    let result = result?;
    saved?;
    Ok(result)
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
