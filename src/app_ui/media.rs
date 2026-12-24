//! Media library page: poster cache, movie/show grids, and Slint callbacks.

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

use slint::{ComponentHandle, Model, SharedString, VecModel};
use std::collections::{BTreeMap, HashMap, HashSet};
use tokio::runtime::Runtime;
use tracing::warn;

use crate::fileparser;
use crate::metadata::tmdb::{MovieDetails, TVSeasonDetails, TVSeriesDetails};
use crate::player::PlaybackQueueItem;
use crate::putio::types::DirectoryNode;
use crate::storage::file_state::{FileStateEntry, FileStateStore};
use crate::storage::matched_store::MatchedStore;
use crate::storage::tmdb_store::TMDBStore;
use crate::{AppWindow, MediaHeroBadge, MediaHeroItem, MediaItem, MediaResumeItem};

use super::metadata_ui::{build_unmatched_candidates_from_tree, fetch_metadata_candidates};
use super::models::UiModels;
use super::ratings::{imdb_label, show_imdb_id, tmdb_label};
use super::state::UiState;
use super::toast::{self, ToastKind};
use super::util::{format_runtime, make_initials};
use super::{Services, VIEW_FILES, VIEW_MEDIA, VIEW_TV_SHOW};

/// Completed artwork downloads are applied in batches this far apart, so a burst of finished
/// posters patches the visible rows once instead of rebuilding the library per poster.
pub(crate) const ARTWORK_FLUSH_DELAY: Duration = Duration::from_millis(100);
/// While the media page is hidden, finished posters wait; this is how often we check for a return.
const ARTWORK_RETURN_POLL: Duration = Duration::from_millis(250);
/// Decoded artwork kept alive on the UI thread. Slint's own image cache is only a few MB, which
/// a single page of posters overflows, so without this every refresh re-decodes every JPEG.
const IMAGE_CACHE_CAPACITY: usize = 256;
const ARTWORK_RETRY_DELAY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct ArtworkState {
    pub pending: HashSet<String>,
    pub failed: HashMap<String, std::time::Instant>,
    /// Artwork paths whose download finished (successfully or not) but are not yet on screen.
    pub completed: Vec<String>,
    /// True while a delayed flush of `completed` is already on its way to the UI thread.
    pub flush_scheduled: bool,
}

impl ArtworkState {
    pub fn can_queue(&self, path: &str) -> bool {
        !self.pending.contains(path)
            && self
                .failed
                .get(path)
                .is_none_or(|at| at.elapsed() >= ARTWORK_RETRY_DELAY)
    }

    fn is_loading(&self, path: &str) -> bool {
        !path.is_empty() && (self.pending.contains(path) || self.can_queue(path))
    }

    /// Records a finished download. Returns true when the caller should schedule a flush.
    pub fn complete(&mut self, path: String, downloaded: bool) -> bool {
        self.pending.remove(&path);
        if downloaded {
            self.failed.remove(&path);
        } else {
            self.failed.insert(path.clone(), std::time::Instant::now());
        }
        self.completed.push(path);
        !std::mem::replace(&mut self.flush_scheduled, true)
    }
}

pub(crate) struct MediaModelRefs<'a> {
    pub(crate) movies: &'a Rc<VecModel<MediaItem>>,
    pub(crate) shows: &'a Rc<VecModel<MediaItem>>,
    pub(crate) resume: &'a Rc<VecModel<MediaResumeItem>>,
    pub(crate) hero_badges: &'a Rc<VecModel<MediaHeroBadge>>,
}

pub(crate) struct MediaCacheRefs<'a> {
    pub(crate) artwork: &'a Arc<Mutex<ArtworkState>>,
    pub(crate) movies: &'a Rc<RefCell<Vec<MediaItem>>>,
    pub(crate) shows: &'a Rc<RefCell<Vec<MediaItem>>>,
    pub(crate) resume: &'a Rc<RefCell<Vec<MediaResumeItem>>>,
    pub(crate) file_state: &'a Rc<RefCell<BTreeMap<String, FileStateEntry>>>,
    pub(crate) tv_episode_ids: &'a Rc<RefCell<HashMap<String, Vec<String>>>>,
}

pub(crate) fn collect_tree_file_ids(node: &DirectoryNode, ids: &mut HashSet<String>) {
    for f in &node.files {
        ids.insert(f.id.to_string());
    }
    for child in &node.children {
        collect_tree_file_ids(child, ids);
    }
}

/// One walk over the tree: file ids, upload times, and a fingerprint of everything the
/// filename parser looks at (so its output can be reused while the tree is unchanged).
fn scan_tree(
    node: &DirectoryNode,
    ids: &mut HashSet<String>,
    created_at: &mut HashMap<String, String>,
    fingerprint: &mut impl Hasher,
) {
    if let Some(dir) = &node.file {
        dir.id.hash(fingerprint);
        dir.name.hash(fingerprint);
    }
    node.files.len().hash(fingerprint);
    for file in &node.files {
        file.id.hash(fingerprint);
        file.name.hash(fingerprint);
        file.size.hash(fingerprint);
        file.file_type.hash(fingerprint);
        file.content_type.hash(fingerprint);
        file.extension.hash(fingerprint);
        let id = file.id.to_string();
        created_at.insert(id.clone(), file.created_at.clone().unwrap_or_default());
        ids.insert(id);
    }
    node.children.len().hash(fingerprint);
    for child in &node.children {
        scan_tree(child, ids, created_at, fingerprint);
    }
}

/// The parts of `fileparser::parse_directory_tree` the unmatched banner needs.
struct ParsedTreeSummary {
    movie_file_ids: Vec<String>,
    show_episode_file_ids: Vec<Vec<String>>,
}

thread_local! {
    /// Regex parsing the whole tree is the slowest part of a refresh; it only depends on the tree.
    static PARSED_TREE: RefCell<Option<(u64, Rc<ParsedTreeSummary>)>> = const { RefCell::new(None) };
}

fn parsed_tree_summary(fingerprint: u64, root: &DirectoryNode) -> Rc<ParsedTreeSummary> {
    if let Some(hit) = PARSED_TREE.with(|cache| {
        cache
            .borrow()
            .as_ref()
            .filter(|(key, _)| *key == fingerprint)
            .map(|(_, summary)| summary.clone())
    }) {
        return hit;
    }
    let lib = fileparser::parse_directory_tree(root);
    let summary = Rc::new(ParsedTreeSummary {
        movie_file_ids: lib.movies.iter().map(|m| m.file_id.clone()).collect(),
        show_episode_file_ids: lib
            .shows
            .values()
            .map(|show| {
                show.seasons
                    .values()
                    .flat_map(|s| s.episodes.iter())
                    .map(|ep| ep.file_id.clone())
                    .collect()
            })
            .collect(),
    });
    PARSED_TREE.with(|cache| *cache.borrow_mut() = Some((fingerprint, summary.clone())));
    summary
}

fn artwork_filename(path: &str) -> Option<String> {
    if path.starts_with("https://") || path.starts_with("http://") {
        use sha2::{Digest, Sha256};
        return Some(format!("remote-{:x}.jpg", Sha256::digest(path.as_bytes())));
    }
    let name = path.trim_start_matches('/');
    if name.is_empty() || name.contains(['/', '\\']) || name == ".." {
        return None;
    }
    Some(name.to_string())
}

fn artwork_url(path: &str, size: &str) -> String {
    if path.starts_with("https://") || path.starts_with("http://") {
        path.to_string()
    } else {
        format!("https://image.tmdb.org/t/p/{size}{path}")
    }
}

/// The poster cache directory, created once instead of on every lookup.
fn artwork_cache_dir() -> Option<&'static Path> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    if let Some(dir) = DIR.get() {
        return Some(dir.as_path());
    }
    let dir = crate::storage::poster_cache_dir().ok()?;
    Some(DIR.get_or_init(|| dir).as_path())
}

pub(crate) fn poster_cache_path(poster_path: &str) -> Option<std::path::PathBuf> {
    let filename = artwork_filename(poster_path)?;
    Some(artwork_cache_dir()?.join(filename))
}

/// Cache path for w1280 images (stored in an `hd/` subdirectory).
fn poster_cache_path_hd(poster_path: &str) -> Option<std::path::PathBuf> {
    let filename = artwork_filename(poster_path)?;
    Some(artwork_cache_dir()?.join("hd").join(filename))
}

/// Small LRU keyed by file path; entries are invalidated when the file's size or mtime changes.
struct BoundedLru<V> {
    capacity: usize,
    clock: u64,
    entries: HashMap<PathBuf, LruEntry<V>>,
}

struct LruEntry<V> {
    value: V,
    stamp: (Option<SystemTime>, u64),
    last_used: u64,
}

impl<V: Clone> BoundedLru<V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, path: &Path, stamp: (Option<SystemTime>, u64)) -> Option<V> {
        self.clock += 1;
        let clock = self.clock;
        let stale = match self.entries.get_mut(path) {
            Some(entry) if entry.stamp == stamp => {
                entry.last_used = clock;
                return Some(entry.value.clone());
            }
            Some(_) => true,
            None => false,
        };
        if stale {
            self.entries.remove(path);
        }
        None
    }

    fn insert(&mut self, path: PathBuf, stamp: (Option<SystemTime>, u64), value: V) {
        self.clock += 1;
        if !self.entries.contains_key(&path) && self.entries.len() >= self.capacity {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            path,
            LruEntry {
                value,
                stamp,
                last_used: self.clock,
            },
        );
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

thread_local! {
    static IMAGE_CACHE: RefCell<BoundedLru<slint::Image>> =
        RefCell::new(BoundedLru::new(IMAGE_CACHE_CAPACITY));
}

/// Decode an image file once and reuse it until it falls out of the LRU or changes on disk.
fn load_image_cached(path: &Path) -> Option<slint::Image> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => meta,
        _ => {
            IMAGE_CACHE.with(|cache| cache.borrow_mut().remove(path));
            return None;
        }
    };
    let stamp = (meta.modified().ok(), meta.len());
    if let Some(image) = IMAGE_CACHE.with(|cache| cache.borrow_mut().get(path, stamp)) {
        return Some(image);
    }
    let image = slint::Image::load_from_path(path).ok()?;
    IMAGE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(path.to_path_buf(), stamp, image.clone())
    });
    Some(image)
}

pub(crate) fn load_cached_poster(poster_path: &str) -> Option<slint::Image> {
    load_image_cached(&poster_cache_path(poster_path)?)
}

/// Load a backdrop at w1280 quality; falls back to w342 if not yet cached.
pub(crate) fn load_cached_backdrop(poster_path: &str) -> Option<slint::Image> {
    poster_cache_path_hd(poster_path)
        .and_then(|path| load_image_cached(&path))
        .or_else(|| load_cached_poster(poster_path))
}

// Publish complete files so a UI refresh cannot decode a half-written image.
fn write_artwork(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT_WRITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!(
        "{}.{}.part",
        std::process::id(),
        NEXT_WRITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// One pooled client for all artwork, so keep-alive connections to the image CDN are reused
/// instead of paying a fresh TCP + TLS handshake per poster.
fn artwork_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .tcp_nodelay(true)
            .user_agent("PutMPV/1.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Fetch `url` into `cache_path`, writing the file on a blocking worker.
async fn fetch_artwork(url: &str, cache_path: PathBuf, timeout: Duration) -> Result<(), String> {
    let resp = artwork_http_client()
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("fetch failed: {e}"))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("reading bytes failed: {e}"))?;
    let display = cache_path.display().to_string();
    tokio::task::spawn_blocking(move || write_artwork(&cache_path, &bytes))
        .await
        .map_err(|e| format!("cache write task failed: {e}"))?
        .map_err(|e| format!("writing {display} failed: {e}"))
}

async fn artwork_exists(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

pub(crate) async fn download_posters(poster_paths: Vec<String>) -> bool {
    let mut downloaded = false;
    for poster_path in &poster_paths {
        let Some(cache_path) = poster_cache_path(poster_path) else {
            continue;
        };
        if artwork_exists(&cache_path).await {
            continue;
        }
        let url = artwork_url(poster_path, "w342");
        match fetch_artwork(&url, cache_path, Duration::from_secs(30)).await {
            Ok(()) => downloaded = true,
            Err(e) => warn!("Poster {poster_path}: {e}"),
        }
    }
    downloaded
}

/// Download a backdrop at w1280 into the `hd/` cache subdirectory.
pub(crate) async fn download_backdrop_hd(poster_path: String) {
    let Some(cache_path) = poster_cache_path_hd(&poster_path) else {
        return;
    };
    if artwork_exists(&cache_path).await {
        return;
    }
    let url = artwork_url(&poster_path, "w1280");
    if let Err(e) = fetch_artwork(&url, cache_path, Duration::from_secs(60)).await {
        warn!("HD backdrop {poster_path}: {e}");
    }
}

/// Which library rows use which artwork, rebuilt on every full refresh. Grid cards never carry a
/// backdrop (nothing draws it), so the HD image is only decoded for the hero and the detail page.
#[derive(Default)]
struct ArtworkIndex {
    /// Poster path -> file ids (`MediaItem::file_id`) of the rows showing it.
    poster_owners: HashMap<String, Vec<SharedString>>,
    /// Row file id -> backdrop path.
    backdrops: HashMap<SharedString, String>,
}

#[derive(Default)]
struct HdBackdropState {
    in_flight: HashSet<String>,
    failed: HashMap<String, Instant>,
}

type ArtworkFlushHandler = Rc<dyn Fn(&AppWindow, Vec<String>)>;

thread_local! {
    static ARTWORK_INDEX: RefCell<ArtworkIndex> = RefCell::default();
    static HD_BACKDROPS: RefCell<HdBackdropState> = RefCell::default();
    /// A handle, not the runtime itself, so thread teardown never drops the runtime.
    static ARTWORK_RUNTIME: RefCell<Option<tokio::runtime::Handle>> = const { RefCell::new(None) };
    static ARTWORK_FLUSH: RefCell<Option<ArtworkFlushHandler>> = const { RefCell::new(None) };
    /// Finished artwork held back while the media page is hidden.
    static DEFERRED_ARTWORK: RefCell<HashSet<String>> = RefCell::default();
    static ARTWORK_RETURN_WATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn backdrop_path_for(file_id: &str) -> Option<String> {
    ARTWORK_INDEX.with(|index| {
        index
            .borrow()
            .backdrops
            .get(file_id)
            .filter(|path| !path.is_empty())
            .cloned()
    })
}

/// Best cached backdrop for a hero or detail item; queues the HD download when it is missing.
fn detail_backdrop(app: &AppWindow, file_id: &str) -> slint::Image {
    let Some(path) = backdrop_path_for(file_id) else {
        return slint::Image::default();
    };
    if let Some(hd) = poster_cache_path_hd(&path).and_then(|p| load_image_cached(&p)) {
        return hd;
    }
    request_hd_backdrop(app, &path);
    load_cached_poster(&path).unwrap_or_default()
}

/// `item` with its backdrop filled in, for the movie detail page.
fn with_detail_backdrop(app: &AppWindow, mut item: MediaItem) -> MediaItem {
    if item.backdrop.size().width == 0 {
        item.backdrop = detail_backdrop(app, item.file_id.as_str());
    }
    item
}

fn request_hd_backdrop(app: &AppWindow, path: &str) {
    let Some(rt) = ARTWORK_RUNTIME.with(|rt| rt.borrow().clone()) else {
        return;
    };
    let queue = HD_BACKDROPS.with(|state| {
        let mut state = state.borrow_mut();
        let recently_failed = state
            .failed
            .get(path)
            .is_some_and(|at| at.elapsed() < ARTWORK_RETRY_DELAY);
        !recently_failed && state.in_flight.insert(path.to_string())
    });
    if !queue {
        return;
    }
    let weak = app.as_weak();
    let path = path.to_string();
    rt.spawn(async move {
        download_backdrop_hd(path.clone()).await;
        let _ = weak.upgrade_in_event_loop(move |app| {
            let hd = poster_cache_path_hd(&path).and_then(|p| load_image_cached(&p));
            HD_BACKDROPS.with(|state| {
                let mut state = state.borrow_mut();
                state.in_flight.remove(&path);
                if hd.is_none() {
                    state.failed.insert(path.clone(), Instant::now());
                }
            });
            if let Some(image) = hd {
                apply_detail_backdrop(&app, &path, image);
            }
        });
    });
}

/// Swap a finished HD backdrop into the hero and the movie detail page, if they still show it.
fn apply_detail_backdrop(app: &AppWindow, path: &str, image: slint::Image) {
    let mut hero = app.get_media_hero();
    if backdrop_path_for(hero.file_id.as_str()).as_deref() == Some(path) {
        hero.backdrop = image.clone();
        app.set_media_hero(hero);
    }
    let mut movie = app.get_movie_item();
    if !movie.file_id.is_empty()
        && backdrop_path_for(movie.file_id.as_str()).as_deref() == Some(path)
    {
        movie.backdrop = image;
        app.set_movie_item(movie);
    }
}

/// Called on the UI thread after `ARTWORK_FLUSH_DELAY`: applies every poster that finished since
/// the last flush by patching only the affected rows.
pub(crate) fn flush_completed_artwork(app: &AppWindow, artwork: &Arc<Mutex<ArtworkState>>) {
    let completed = {
        let mut state = artwork.lock().unwrap();
        state.flush_scheduled = false;
        std::mem::take(&mut state.completed)
    };
    if completed.is_empty() {
        return;
    }
    if app.get_view() != VIEW_MEDIA {
        // The movie page may be showing one of these posters right now; that patch is cheap.
        patch_movie_item_poster(app, &completed);
        DEFERRED_ARTWORK.with(|deferred| deferred.borrow_mut().extend(completed));
        arm_artwork_return_watch(app);
        return;
    }
    run_artwork_flush(app, completed);
}

fn run_artwork_flush(app: &AppWindow, paths: Vec<String>) {
    if let Some(handler) = ARTWORK_FLUSH.with(|h| h.borrow().clone()) {
        handler(app, paths);
    }
}

/// Polls (cheaply, without repainting) until the media page is visible again, then applies the
/// posters that finished while it was hidden.
fn arm_artwork_return_watch(app: &AppWindow) {
    if ARTWORK_RETURN_WATCH.with(|armed| armed.replace(true)) {
        return;
    }
    schedule_artwork_return_check(app.as_weak());
}

fn schedule_artwork_return_check(weak: slint::Weak<AppWindow>) {
    slint::Timer::single_shot(ARTWORK_RETURN_POLL, move || {
        let Some(app) = weak.upgrade() else {
            ARTWORK_RETURN_WATCH.with(|armed| armed.set(false));
            return;
        };
        if app.get_view() != VIEW_MEDIA {
            schedule_artwork_return_check(weak);
            return;
        }
        ARTWORK_RETURN_WATCH.with(|armed| armed.set(false));
        let paths: Vec<String> =
            DEFERRED_ARTWORK.with(|deferred| deferred.borrow_mut().drain().collect());
        if !paths.is_empty() {
            run_artwork_flush(&app, paths);
        }
    });
}

/// Poster images for the rows that use any of `paths`, keyed by row file id.
fn poster_updates(paths: &[String]) -> HashMap<SharedString, slint::Image> {
    let owners: Vec<(String, Vec<SharedString>)> = ARTWORK_INDEX.with(|index| {
        let index = index.borrow();
        paths
            .iter()
            .filter_map(|path| {
                index
                    .poster_owners
                    .get(path)
                    .map(|ids| (path.clone(), ids.clone()))
            })
            .collect()
    });
    let mut updates = HashMap::new();
    for (path, ids) in owners {
        // A failed download still clears the loading state, showing the initials placeholder.
        let image = load_cached_poster(&path).unwrap_or_default();
        for id in ids {
            updates.insert(id, image.clone());
        }
    }
    updates
}

fn patch_movie_item_poster(app: &AppWindow, paths: &[String]) {
    let mut movie = app.get_movie_item();
    if movie.file_id.is_empty() {
        return;
    }
    if let Some(image) = poster_updates(paths).remove(&movie.file_id) {
        movie.poster = image;
        movie.poster_loading = false;
        app.set_movie_item(movie);
    }
}

/// Update the poster of only the rows (and hero / detail item) that use one of `paths`.
fn patch_artwork_rows(
    app: &AppWindow,
    models: &MediaModelRefs<'_>,
    cache: &MediaCacheRefs<'_>,
    paths: &[String],
) {
    let updates = poster_updates(paths);
    if updates.is_empty() {
        return;
    }
    let patch_item = |item: &mut MediaItem| -> bool {
        match updates.get(&item.file_id) {
            Some(image) => {
                item.poster = image.clone();
                item.poster_loading = false;
                true
            }
            None => false,
        }
    };
    let patch_resume = |item: &mut MediaResumeItem| -> bool {
        match updates.get(&item.file_id) {
            Some(image) => {
                item.poster = image.clone();
                item.poster_loading = false;
                true
            }
            None => false,
        }
    };

    cache.movies.borrow_mut().iter_mut().for_each(|item| {
        patch_item(item);
    });
    cache.shows.borrow_mut().iter_mut().for_each(|item| {
        patch_item(item);
    });
    cache.resume.borrow_mut().iter_mut().for_each(|item| {
        patch_resume(item);
    });

    for model in [models.movies, models.shows] {
        for row in 0..model.row_count() {
            if let Some(mut item) = model.row_data(row) {
                if patch_item(&mut item) {
                    model.set_row_data(row, item);
                }
            }
        }
    }
    for row in 0..models.resume.row_count() {
        if let Some(mut item) = models.resume.row_data(row) {
            if patch_resume(&mut item) {
                models.resume.set_row_data(row, item);
            }
        }
    }

    let mut hero = app.get_media_hero();
    if let Some(image) = updates.get(&hero.file_id) {
        hero.poster = image.clone();
        app.set_media_hero(hero);
    }
    let mut movie = app.get_movie_item();
    if !movie.file_id.is_empty() && patch_item(&mut movie) {
        app.set_movie_item(movie);
    }
}

fn remaining_label(entry: &crate::storage::file_state::FileStateEntry) -> String {
    if entry.duration_secs <= 0.0 || entry.position_secs >= entry.duration_secs {
        return format!(
            "{}% watched",
            (entry.progress_ratio() * 100.0).round() as i32
        );
    }
    let remaining = (entry.duration_secs - entry.position_secs).max(0.0).round() as i64;
    let minutes = ((remaining + 59) / 60).max(1);
    if minutes >= 60 {
        let h = minutes / 60;
        let m = minutes % 60;
        if m == 0 {
            format!("{h}h left")
        } else {
            format!("{h}h {m}m left")
        }
    } else {
        format!("{minutes} min left")
    }
}

fn genre_line(names: &[crate::metadata::tmdb::Genre]) -> String {
    names
        .iter()
        .filter_map(|g| {
            let name = g.name.trim();
            (!name.is_empty()).then_some(name)
        })
        .take(4)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn hero_badges_from_item(item: &MediaItem) -> Vec<MediaHeroBadge> {
    item.genre_line
        .split(" · ")
        .filter(|s| !s.trim().is_empty())
        .take(4)
        .map(|s| MediaHeroBadge { text: s.into() })
        .collect()
}

fn hero_from_item(item: &MediaItem) -> MediaHeroItem {
    let resume_label = if item.progress > 0.0 && item.progress < 0.9 {
        format!(
            "Resume · {}% watched",
            (item.progress * 100.0).round() as i32
        )
    } else {
        "Play".to_string()
    };
    MediaHeroItem {
        title: item.title.clone(),
        rating: item.rating.clone(),
        imdb_rating: item.imdb_rating.clone(),
        years: item.year_label.clone(),
        stats_line: item.stats_label.clone(),
        overview: item.overview.clone(),
        resume_label: resume_label.as_str().into(),
        poster: item.poster.clone(),
        backdrop: item.backdrop.clone(),
        progress: item.progress,
        is_tv: item.is_tv,
        initials: item.initials.clone(),
        file_id: item.file_id.clone(),
        continuing: false,
    }
}

fn max_created_at(file_ids: &[String], created_at_map: &HashMap<String, String>) -> String {
    file_ids
        .iter()
        .filter_map(|id| created_at_map.get(id))
        .max()
        .cloned()
        .unwrap_or_default()
}

fn movie_is_watched(file_id: &str, entries: &BTreeMap<String, FileStateEntry>) -> bool {
    entries
        .get(file_id)
        .map(FileStateEntry::is_completed)
        .unwrap_or(false)
}

fn series_is_watched(
    episode_file_ids: &[String],
    entries: &BTreeMap<String, FileStateEntry>,
) -> bool {
    !episode_file_ids.is_empty()
        && episode_file_ids.iter().all(|id| {
            entries
                .get(id)
                .map(FileStateEntry::is_completed)
                .unwrap_or(false)
        })
}

fn media_item_is_watched(
    item: &MediaItem,
    entries: &BTreeMap<String, FileStateEntry>,
    tv_episode_ids: &HashMap<String, Vec<String>>,
) -> bool {
    if item.is_tv {
        tv_episode_ids
            .get(item.file_id.as_str())
            .map(|ids| series_is_watched(ids, entries))
            .unwrap_or(false)
    } else {
        movie_is_watched(item.file_id.as_str(), entries)
    }
}

fn sort_media_items(items: &mut [MediaItem], sort_index: i32) {
    match sort_index {
        1 => items.sort_by(|a, b| b.added_at.cmp(&a.added_at)),
        _ => {
            #[allow(clippy::unnecessary_sort_by)]
            items.sort_by(|a, b| a.title.cmp(&b.title));
        }
    }
}

fn media_matches(
    item: &MediaItem,
    query: &str,
    filter_index: i32,
    entries: &BTreeMap<String, FileStateEntry>,
    tv_episode_ids: &HashMap<String, Vec<String>>,
) -> bool {
    if filter_index == 1 && item.is_tv {
        return false;
    }
    if filter_index == 2 && !item.is_tv {
        return false;
    }
    if filter_index == 3 && media_item_is_watched(item, entries, tv_episode_ids) {
        return false;
    }
    if query.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {}",
        item.title, item.meta, item.overview, item.genre_line
    )
    .to_lowercase();
    haystack.contains(query)
}

fn resume_matches(
    item: &MediaResumeItem,
    query: &str,
    filter_index: i32,
    entries: &BTreeMap<String, FileStateEntry>,
    tv_episode_ids: &HashMap<String, Vec<String>>,
) -> bool {
    if filter_index == 1 && item.kind != "MOVIE" {
        return false;
    }
    if filter_index == 2 && item.kind != "TV" {
        return false;
    }
    if filter_index == 3 {
        let watched = if item.kind == "TV" {
            tv_episode_ids
                .get(item.file_id.as_str())
                .map(|ids| series_is_watched(ids, entries))
                .unwrap_or(false)
        } else {
            movie_is_watched(item.file_id.as_str(), entries)
        };
        if watched {
            return false;
        }
    }
    if query.is_empty() {
        return true;
    }
    let haystack = format!("{} {}", item.title, item.detail).to_lowercase();
    haystack.contains(query)
}

fn apply_media_filter(app: &AppWindow, models: &MediaModelRefs<'_>, cache: &MediaCacheRefs<'_>) {
    let query = app.get_media_query().trim().to_lowercase();
    let filter_index = app.get_media_filter_index();
    let sort_index = app.get_media_sort_index();
    let entries = cache.file_state.borrow();
    let tv_episode_ids = cache.tv_episode_ids.borrow();

    let mut movies: Vec<MediaItem> = cache
        .movies
        .borrow()
        .iter()
        .filter(|item| media_matches(item, &query, filter_index, &entries, &tv_episode_ids))
        .cloned()
        .collect();
    let mut shows: Vec<MediaItem> = cache
        .shows
        .borrow()
        .iter()
        .filter(|item| media_matches(item, &query, filter_index, &entries, &tv_episode_ids))
        .cloned()
        .collect();
    let resume: Vec<MediaResumeItem> = cache
        .resume
        .borrow()
        .iter()
        .filter(|item| resume_matches(item, &query, filter_index, &entries, &tv_episode_ids))
        .cloned()
        .collect();

    sort_media_items(&mut movies, sort_index);
    sort_media_items(&mut shows, sort_index);

    let continuing = resume.first().and_then(|r| {
        movies
            .iter()
            .chain(shows.iter())
            .find(|item| item.file_id == r.file_id)
    });
    let hero_source = continuing
        .or_else(|| shows.first())
        .or_else(|| movies.first());

    if let Some(item) = hero_source {
        let mut hero = hero_from_item(item);
        // Only the hero decodes a full-size backdrop; grid cards never draw one.
        hero.backdrop = detail_backdrop(app, item.file_id.as_str());
        hero.continuing = continuing.is_some();
        app.set_media_hero(hero);
        models.hero_badges.set_vec(hero_badges_from_item(item));
    } else {
        app.set_media_hero(MediaHeroItem::default());
        models.hero_badges.set_vec(Vec::new());
    }

    models.movies.set_vec(movies);
    models.shows.set_vec(shows);
    models.resume.set_vec(resume);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_media_ui(
    app: &AppWindow,
    models: &MediaModelRefs<'_>,
    cache: &MediaCacheRefs<'_>,
    tree: &Arc<RwLock<crate::putio::types::UnifiedDirectoryTree>>,
    matched_store: &Arc<MatchedStore>,
    tmdb_store: &Arc<TMDBStore>,
    tvmaze_store: &Arc<crate::storage::tvmaze_store::TVMazeStore>,
    imdb_store: &Arc<crate::storage::imdb_store::ImdbStore>,
    file_state: &Arc<RwLock<FileStateStore>>,
) -> Vec<String> {
    let mut matched = matched_store.get_matched_snapshot().unwrap_or_default();
    let mut tmdb_cache = tmdb_store.get_cache_snapshot().unwrap_or_default();
    super::media_library::merge_tvmaze(
        &mut tmdb_cache,
        &mut matched,
        &tvmaze_store.get_cache_snapshot().unwrap_or_default(),
    );
    let order =
        super::media_library::library_order(&tmdb_cache, &mut matched, &tree.read().unwrap().root);
    let imdb_cache = imdb_store.get_cache_snapshot().unwrap_or_default();
    let file_state_entries = file_state.read().unwrap().entries().clone();

    let mut existing_file_ids = HashSet::<String>::new();
    let mut created_at_map = HashMap::<String, String>::new();
    let parsed_tree = {
        let tree_guard = tree.read().unwrap();
        let mut fingerprint = std::hash::DefaultHasher::new();
        scan_tree(
            &tree_guard.root,
            &mut existing_file_ids,
            &mut created_at_map,
            &mut fingerprint,
        );
        parsed_tree_summary(fingerprint.finish(), &tree_guard.root)
    };

    let mut movie_details_map: HashMap<i32, MovieDetails> = HashMap::new();
    for (id_str, sub) in &tmdb_cache.movies {
        if let Ok(mid) = id_str.parse::<i32>() {
            let preferred = sub.get("details_en-US").or_else(|| {
                sub.keys()
                    .find(|k| k.starts_with("details_"))
                    .and_then(|k| sub.get(k))
            });
            if let Some(entry) = preferred {
                if let Ok(d) = serde_json::from_value::<MovieDetails>(entry.data.clone()) {
                    movie_details_map.insert(mid, d);
                }
            }
        }
    }

    let mut episode_to_series: HashMap<i32, i32> = HashMap::new();
    let mut episode_display: HashMap<i32, (i32, i32, String)> = HashMap::new();
    let mut series_details_map: HashMap<i32, TVSeriesDetails> = HashMap::new();
    for (id_str, sub) in &tmdb_cache.tv {
        if let Ok(series_id) = id_str.parse::<i32>() {
            let preferred = sub.get("details_en-US").or_else(|| {
                sub.keys()
                    .find(|k| k.starts_with("details_"))
                    .and_then(|k| sub.get(k))
            });
            if let Some(entry) = preferred {
                if let Ok(d) = serde_json::from_value::<TVSeriesDetails>(entry.data.clone()) {
                    series_details_map.insert(series_id, d);
                }
            }
            for (key, entry) in sub {
                if key.starts_with("season_") {
                    if let Ok(season) =
                        serde_json::from_value::<TVSeasonDetails>(entry.data.clone())
                    {
                        for ep in &season.episodes {
                            if ep.id != 0 {
                                episode_to_series.insert(ep.id, series_id);
                                episode_display.insert(
                                    ep.id,
                                    (
                                        season.season_number,
                                        order.get(&ep.id).copied().unwrap_or(ep.episode_number),
                                        ep.name.clone(),
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    let mut movie_groups: std::collections::BTreeMap<i32, (MovieDetails, String)> =
        std::collections::BTreeMap::new();
    for (file_id, &tmdb_id) in &matched.movies {
        if !existing_file_ids.contains(file_id) {
            continue;
        }
        let Some(details) = movie_details_map.get(&tmdb_id) else {
            continue;
        };
        movie_groups
            .entry(tmdb_id)
            .or_insert_with(|| (details.clone(), file_id.clone()));
    }

    let mut missing_posters: Vec<String> = Vec::new();
    let mut artwork_index = ArtworkIndex::default();
    // Snapshot instead of holding the lock while posters decode: download tasks take it too.
    let artwork_state = {
        let state = cache.artwork.lock().unwrap();
        ArtworkState {
            pending: state.pending.clone(),
            failed: state.failed.clone(),
            ..Default::default()
        }
    };

    let mut movies: Vec<MediaItem> = movie_groups
        .into_values()
        .map(|(d, file_id)| {
            let year = d.release_date.get(..4).unwrap_or("").to_string();
            let rt = format_runtime(d.runtime);
            let meta = match (year.is_empty(), rt.is_empty()) {
                (true, true) => String::new(),
                (true, false) => rt.clone(),
                (false, true) => year.clone(),
                (false, false) => format!("{year} · {rt}"),
            };
            let rating = tmdb_label(d.vote_average, d.vote_count, false);
            let imdb_rating = imdb_label(&imdb_cache, &d.imdb_id, false);
            let progress = file_state_entries
                .get(&file_id)
                .map(|e| e.progress_ratio())
                .unwrap_or(0.0);
            let poster = if d.poster_path.is_empty() {
                Default::default()
            } else if let Some(img) = load_cached_poster(&d.poster_path) {
                img
            } else {
                missing_posters.push(d.poster_path.clone());
                Default::default()
            };
            let file_key = SharedString::from(file_id.as_str());
            if !d.poster_path.is_empty() {
                artwork_index
                    .poster_owners
                    .entry(d.poster_path.clone())
                    .or_default()
                    .push(file_key.clone());
            }
            if !d.backdrop_path.is_empty() {
                artwork_index
                    .backdrops
                    .insert(file_key.clone(), d.backdrop_path.clone());
            }
            let genres = genre_line(&d.genres);
            let added_at = created_at_map.get(&file_id).cloned().unwrap_or_default();
            MediaItem {
                title: d.title.as_str().into(),
                meta: meta.as_str().into(),
                rating: rating.as_str().into(),
                imdb_rating: imdb_rating.as_str().into(),
                poster_loading: poster.size().width == 0
                    && artwork_state.is_loading(&d.poster_path),
                poster,
                backdrop: Default::default(),
                overview: d.overview.as_str().into(),
                year_label: year.as_str().into(),
                stats_label: rt.as_str().into(),
                genre_line: genres.as_str().into(),
                resolution: "".into(),
                progress,
                is_tv: false,
                initials: make_initials(&d.title),
                file_id: file_key,
                added_at: added_at.as_str().into(),
            }
        })
        .collect();
    // `sort_by_key` would need an owned key here; compare SharedString values directly.
    #[allow(clippy::unnecessary_sort_by)]
    movies.sort_by(|a, b| a.title.cmp(&b.title));

    let mut show_groups: std::collections::BTreeMap<
        i32,
        (
            TVSeriesDetails,
            std::collections::BTreeSet<i32>,
            usize,
            Vec<String>,
        ),
    > = std::collections::BTreeMap::new();
    for (file_id, &episode_id) in &matched.tv {
        if !existing_file_ids.contains(file_id) {
            continue;
        }
        let Some(&series_id) = episode_to_series.get(&episode_id) else {
            continue;
        };
        let Some(details) = series_details_map.get(&series_id) else {
            continue;
        };
        let entry = show_groups.entry(series_id).or_insert_with(|| {
            (
                details.clone(),
                std::collections::BTreeSet::new(),
                0,
                Vec::new(),
            )
        });
        // `episode_display` already holds every cached season's episodes, so there is no need
        // to deserialize the season JSON again for each matched file.
        if let Some(&(season_number, _, _)) = episode_display.get(&episode_id) {
            entry.1.insert(season_number);
        }
        entry.2 += 1;
        entry.3.push(file_id.clone());
    }

    let mut tv_episode_ids = HashMap::<String, Vec<String>>::new();
    let mut shows: Vec<MediaItem> = show_groups
        .into_iter()
        .map(|(series_id, (d, seasons, ep_count, file_ids))| {
            tv_episode_ids.insert(format!("tv:{series_id}"), file_ids.clone());
            let year = d.first_air_date.get(..4).unwrap_or("").to_string();
            let season_count = if seasons.is_empty() {
                d.number_of_seasons.max(1)
            } else {
                seasons.len() as i32
            };
            let meta = format!(
                "{season_count}S · {ep_count}E{}",
                if year.is_empty() {
                    String::new()
                } else {
                    format!(" · {year}")
                }
            );
            let rating = tmdb_label(d.vote_average, d.vote_count, false);
            let imdb_rating = tmdb_cache
                .tv
                .get(&series_id.to_string())
                .map(|sub| imdb_label(&imdb_cache, &show_imdb_id(sub), false))
                .unwrap_or_default();
            let poster = if d.poster_path.is_empty() {
                Default::default()
            } else if let Some(img) = load_cached_poster(&d.poster_path) {
                img
            } else {
                missing_posters.push(d.poster_path.clone());
                Default::default()
            };
            let show_file_id = SharedString::from(format!("tv:{series_id}"));
            if !d.poster_path.is_empty() {
                artwork_index
                    .poster_owners
                    .entry(d.poster_path.clone())
                    .or_default()
                    .push(show_file_id.clone());
            }
            if !d.backdrop_path.is_empty() {
                artwork_index
                    .backdrops
                    .insert(show_file_id.clone(), d.backdrop_path.clone());
            }
            let progress_total: f32 = file_ids
                .iter()
                .map(|id| {
                    file_state_entries
                        .get(id)
                        .map(|entry| entry.progress_ratio())
                        .unwrap_or(0.0)
                })
                .sum();
            let progress = if file_ids.is_empty() {
                0.0
            } else {
                (progress_total / file_ids.len() as f32).clamp(0.0, 1.0)
            };
            let genres = genre_line(&d.genres);
            let stats_label = format!(
                "{season_count} season{} · {ep_count} episode{}",
                if season_count == 1 { "" } else { "s" },
                if ep_count == 1 { "" } else { "s" }
            );
            let added_at = max_created_at(&file_ids, &created_at_map);
            MediaItem {
                title: d.name.as_str().into(),
                meta: meta.as_str().into(),
                rating: rating.as_str().into(),
                imdb_rating: imdb_rating.as_str().into(),
                poster_loading: poster.size().width == 0
                    && artwork_state.is_loading(&d.poster_path),
                poster,
                backdrop: Default::default(),
                overview: d.overview.as_str().into(),
                year_label: year.as_str().into(),
                stats_label: stats_label.as_str().into(),
                genre_line: genres.as_str().into(),
                resolution: "".into(),
                progress,
                is_tv: true,
                initials: make_initials(&d.name),
                file_id: show_file_id,
                added_at: added_at.as_str().into(),
            }
        })
        .collect();
    // `sort_by_key` would need an owned key here; compare SharedString values directly.
    #[allow(clippy::unnecessary_sort_by)]
    shows.sort_by(|a, b| a.title.cmp(&b.title));

    let mut resume_rows: Vec<(i64, MediaResumeItem)> = Vec::new();
    for movie in &movies {
        let Some(entry) = file_state_entries.get(movie.file_id.as_str()) else {
            continue;
        };
        let progress = entry.progress_ratio();
        if !(0.05..0.9).contains(&progress) {
            continue;
        }
        resume_rows.push((
            entry.updated_at,
            MediaResumeItem {
                title: movie.title.clone(),
                kind: "MOVIE".into(),
                detail: "Movie".into(),
                left_label: remaining_label(entry).as_str().into(),
                poster_loading: movie.poster_loading,
                poster: movie.poster.clone(),
                initials: movie.initials.clone(),
                progress,
                file_id: movie.file_id.clone(),
            },
        ));
    }

    for (file_id, &episode_id) in &matched.tv {
        if !existing_file_ids.contains(file_id) {
            continue;
        }
        let Some(entry) = file_state_entries.get(file_id) else {
            continue;
        };
        let progress = entry.progress_ratio();
        if !(0.05..0.9).contains(&progress) {
            continue;
        }
        let Some(series_id) = episode_to_series.get(&episode_id) else {
            continue;
        };
        let series_file_id = format!("tv:{series_id}");
        let Some(show) = shows.iter().find(|item| item.file_id == series_file_id) else {
            continue;
        };
        let detail = episode_display
            .get(&episode_id)
            .map(|(season, episode, name)| {
                if name.trim().is_empty() {
                    format!("S{season} · E{episode}")
                } else {
                    format!("S{season} · E{episode} - {name}")
                }
            })
            .unwrap_or_else(|| "Episode".to_string());
        resume_rows.push((
            entry.updated_at,
            MediaResumeItem {
                title: show.title.clone(),
                kind: "TV".into(),
                detail: detail.as_str().into(),
                left_label: remaining_label(entry).as_str().into(),
                poster_loading: show.poster_loading,
                poster: show.poster.clone(),
                initials: show.initials.clone(),
                progress,
                file_id: show.file_id.clone(),
            },
        ));
    }
    resume_rows.sort_by_key(|row| std::cmp::Reverse(row.0));
    let resume_items: Vec<MediaResumeItem> = resume_rows
        .into_iter()
        .map(|(_, row)| row)
        .take(10)
        .collect();

    let unmatched_movies = parsed_tree
        .movie_file_ids
        .iter()
        .filter(|id| !matched.movies.contains_key(*id) || !existing_file_ids.contains(*id))
        .count();
    let unmatched_shows = parsed_tree
        .show_episode_file_ids
        .iter()
        .filter(|episodes| episodes.iter().any(|id| !matched.tv.contains_key(id)))
        .count();
    let unmatched_total = unmatched_movies + unmatched_shows;

    let unmatched_title = if unmatched_total == 0 {
        String::new()
    } else {
        format!(
            "{unmatched_total} unmatched item{}",
            if unmatched_total == 1 { "" } else { "s" }
        )
    };
    let unmatched_detail = {
        let mut parts = Vec::new();
        if unmatched_movies > 0 {
            parts.push(format!(
                "{} movie{}",
                unmatched_movies,
                if unmatched_movies == 1 { "" } else { "s" }
            ));
        }
        if unmatched_shows > 0 {
            parts.push(format!(
                "{} show{}",
                unmatched_shows,
                if unmatched_shows == 1 { "" } else { "s" }
            ));
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("{} still need metadata", parts.join(" and "))
        }
    };

    ARTWORK_INDEX.with(|index| *index.borrow_mut() = artwork_index);
    // Everything on disk is picked up by this rebuild, including posters held back while hidden.
    DEFERRED_ARTWORK.with(|deferred| deferred.borrow_mut().clear());

    let selected = app.get_movie_item().file_id;
    if let Some(movie) = movies.iter().find(|item| item.file_id == selected) {
        app.set_movie_item(with_detail_backdrop(app, movie.clone()));
    }
    *cache.movies.borrow_mut() = movies;
    *cache.shows.borrow_mut() = shows;
    *cache.resume.borrow_mut() = resume_items;
    *cache.file_state.borrow_mut() = file_state_entries;
    *cache.tv_episode_ids.borrow_mut() = tv_episode_ids;
    apply_media_filter(app, models, cache);
    app.set_media_has_unmatched(unmatched_total > 0);
    app.set_media_unmatched_title(unmatched_title.as_str().into());
    app.set_media_unmatched_detail(unmatched_detail.as_str().into());

    missing_posters.sort_unstable();
    missing_posters.dedup();
    missing_posters
}

/// Optional background refresh of a show's IMDb ratings; re-renders only on change.
fn refresh_show_imdb_ratings(
    app: &AppWindow,
    series_id: i32,
    seasons: Vec<i32>,
    metadata_api: &Arc<crate::metadata::MetadataAPI>,
    tvmaze_store: &Arc<crate::storage::tvmaze_store::TVMazeStore>,
    rt: &Arc<Runtime>,
) {
    // Negative IDs are TVMaze shows, which only carry a show level IMDb ID.
    let tvmaze_imdb_ids = (series_id < 0)
        .then(|| {
            tvmaze_store
                .get_cached_data(&format!("show_{}_details", -series_id))
                .and_then(|data| {
                    serde_json::from_value::<crate::metadata::tvmaze::TVMazeShow>(data).ok()
                })
                .and_then(|show| show.externals.imdb)
        })
        .flatten()
        .into_iter()
        .collect::<Vec<_>>();
    let api = metadata_api.clone();
    let weak = app.as_weak();
    rt.spawn(async move {
        let changed = if series_id > 0 {
            api.refresh_imdb_tv_ratings(series_id, &seasons).await
        } else {
            api.refresh_imdb_ratings(&tvmaze_imdb_ids).await
        };
        if changed {
            let _ = weak.upgrade_in_event_loop(move |app| {
                if app.get_tv_show_series_id() == series_id {
                    app.invoke_tv_show_season_changed(app.get_tv_show_season_idx());
                }
                app.invoke_media_refresh();
            });
        }
    });
}

pub(crate) fn install(
    app: &AppWindow,
    media_refresh: std::rc::Rc<dyn Fn()>,
    services: &Services,
    state: &UiState,
    models: &UiModels,
    rt: &Arc<Runtime>,
    embedded_player: &crate::player::EmbeddedPlayer,
) {
    let weak = app.as_weak();
    let tree = state.tree.clone();
    let matched_store = services.matched_store.clone();
    let tmdb_store = services.tmdb_store.clone();
    let tvmaze_store = services.tvmaze_store.clone();
    let imdb_store = services.imdb_store.clone();
    let metadata_api = services.metadata_api.clone();
    let tmdb_api = services.tmdb_api.clone();
    let tvmaze_api = services.tvmaze_api.clone();
    let embedded_player = embedded_player.clone();
    let watch_sync = services.watch_sync.clone();

    ARTWORK_RUNTIME.with(|slot| *slot.borrow_mut() = Some(rt.handle().clone()));
    let flush_handler: ArtworkFlushHandler = Rc::new({
        let media_movies = models.media_movies.clone();
        let media_shows = models.media_shows.clone();
        let media_resume = models.media_resume.clone();
        let media_hero_badges = models.media_hero_badges.clone();
        let artwork = state.media_artwork.clone();
        let all_movies = state.media_all_movies.clone();
        let all_shows = state.media_all_shows.clone();
        let all_resume = state.media_all_resume.clone();
        let media_file_state = state.media_file_state.clone();
        let media_tv_episode_ids = state.media_tv_episode_ids.clone();
        move |app: &AppWindow, paths: Vec<String>| {
            let media_models = MediaModelRefs {
                movies: &media_movies,
                shows: &media_shows,
                resume: &media_resume,
                hero_badges: &media_hero_badges,
            };
            let media_cache = MediaCacheRefs {
                artwork: &artwork,
                movies: &all_movies,
                shows: &all_shows,
                resume: &all_resume,
                file_state: &media_file_state,
                tv_episode_ids: &media_tv_episode_ids,
            };
            patch_artwork_rows(app, &media_models, &media_cache, &paths);
        }
    });
    ARTWORK_FLUSH.with(|slot| *slot.borrow_mut() = Some(flush_handler));

    app.on_media_refresh({
        let refresh = media_refresh.clone();
        move || refresh()
    });

    app.on_media_filter_changed({
        let weak = weak.clone();
        let media_movies_model = models.media_movies.clone();
        let media_shows_model = models.media_shows.clone();
        let media_resume_model = models.media_resume.clone();
        let media_hero_badges_model = models.media_hero_badges.clone();
        let artwork = state.media_artwork.clone();
        let all_movies = state.media_all_movies.clone();
        let all_shows = state.media_all_shows.clone();
        let all_resume = state.media_all_resume.clone();
        let media_file_state = state.media_file_state.clone();
        let media_tv_episode_ids = state.media_tv_episode_ids.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                let media_models = MediaModelRefs {
                    movies: &media_movies_model,
                    shows: &media_shows_model,
                    resume: &media_resume_model,
                    hero_badges: &media_hero_badges_model,
                };
                let media_cache = MediaCacheRefs {
                    artwork: &artwork,
                    movies: &all_movies,
                    shows: &all_shows,
                    resume: &all_resume,
                    file_state: &media_file_state,
                    tv_episode_ids: &media_tv_episode_ids,
                };
                apply_media_filter(&app, &media_models, &media_cache);
            }
        }
    });

    app.on_media_sort_changed({
        let weak = weak.clone();
        let media_movies_model = models.media_movies.clone();
        let media_shows_model = models.media_shows.clone();
        let media_resume_model = models.media_resume.clone();
        let media_hero_badges_model = models.media_hero_badges.clone();
        let artwork = state.media_artwork.clone();
        let all_movies = state.media_all_movies.clone();
        let all_shows = state.media_all_shows.clone();
        let all_resume = state.media_all_resume.clone();
        let media_file_state = state.media_file_state.clone();
        let media_tv_episode_ids = state.media_tv_episode_ids.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                let media_models = MediaModelRefs {
                    movies: &media_movies_model,
                    shows: &media_shows_model,
                    resume: &media_resume_model,
                    hero_badges: &media_hero_badges_model,
                };
                let media_cache = MediaCacheRefs {
                    artwork: &artwork,
                    movies: &all_movies,
                    shows: &all_shows,
                    resume: &all_resume,
                    file_state: &media_file_state,
                    tv_episode_ids: &media_tv_episode_ids,
                };
                apply_media_filter(&app, &media_models, &media_cache);
            }
        }
    });

    app.on_media_item_clicked({
        let weak = weak.clone();
        let tree = tree.clone();
        let matched_store = matched_store.clone();
        let tmdb_store = tmdb_store.clone();
        let tvmaze_store = tvmaze_store.clone();
        let imdb_store = imdb_store.clone();
        let metadata_api = metadata_api.clone();
        let file_state = services.file_state.clone();
        let tv_show_seasons_model = models.tv_seasons.clone();
        let tv_show_episodes_model = models.tv_episodes.clone();
        let tv_show_hero_badges_model = models.tv_hero_badges.clone();
        let tv_show_detail_items_model = models.tv_detail_items.clone();
        let movies = state.media_all_movies.clone();
        let rt = rt.clone();
        move |file_id| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            if file_id.is_empty() {
                app.set_view(VIEW_FILES);
                return;
            }
            if let Some(rest) = file_id.strip_prefix("tv:") {
                if let Ok(sid) = rest.parse::<i32>() {
                    app.set_tv_show_series_id(sid);
                    app.set_tv_show_expanded_episode_idx(-1);
                    super::tv_show::refresh_tv_show_ui(
                        &app,
                        sid,
                        None,
                        &tree,
                        &matched_store,
                        &tmdb_store,
                        &tvmaze_store,
                        &imdb_store,
                        &file_state,
                        &tv_show_seasons_model,
                        &tv_show_episodes_model,
                        &tv_show_hero_badges_model,
                        &tv_show_detail_items_model,
                        &rt,
                    );
                    app.set_view(VIEW_TV_SHOW);
                    let seasons = tv_show_seasons_model
                        .iter()
                        .map(|tab| tab.season_number)
                        .collect::<Vec<_>>();
                    refresh_show_imdb_ratings(
                        &app,
                        sid,
                        seasons,
                        &metadata_api,
                        &tvmaze_store,
                        &rt,
                    );
                    return;
                }
            }
            let movie = movies
                .borrow()
                .iter()
                .find(|item| item.file_id == file_id)
                .cloned();
            if let Some(movie) = movie {
                app.set_movie_item(with_detail_backdrop(&app, movie));
                app.set_view(super::VIEW_MOVIE);
                app.invoke_movie_details_refresh();
            }
        }
    });

    app.on_media_play({
        let weak = weak.clone();
        let movies = state.media_all_movies.clone();
        let embedded_player = embedded_player.clone();
        move |file_id| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            if file_id.starts_with("tv:") {
                // A series needs an episode choice; keep its existing navigation.
                app.invoke_media_item_clicked(file_id);
                return;
            }
            let Ok(id) = file_id.parse::<u64>() else {
                return;
            };
            let movie = movies
                .borrow()
                .iter()
                .find(|item| item.file_id == file_id)
                .map(|item| PlaybackQueueItem {
                    file_id: id,
                    title: item.title.to_string(),
                    meta: item.meta.to_string(),
                    episode: None,
                });
            if let Some(movie) = movie {
                embedded_player.play_queue(&app, vec![movie], id);
            }
        }
    });

    app.on_media_watch_toggle({
        let weak = weak.clone();
        let file_state = services.file_state.clone();
        let watch_sync = watch_sync.clone();
        let media_refresh = media_refresh.clone();
        move |file_id| {
            let Ok(id) = file_id.as_str().parse::<u64>() else {
                return;
            };
            let currently_watched = file_state
                .read()
                .unwrap()
                .entries()
                .get(&id.to_string())
                .map(|entry| entry.is_completed())
                .unwrap_or(false);
            watch_sync.mark_watched(id, !currently_watched);
            media_refresh();
            if let Some(app) = weak.upgrade() {
                app.invoke_request_refresh();
                app.invoke_settings_refresh();
            }
        }
    });

    app.on_media_scrape_unmatched({
        let weak = weak.clone();
        let tree = tree.clone();
        let matched_store = matched_store.clone();
        let metadata_api = metadata_api.clone();
        let tmdb_api = tmdb_api.clone();
        let tvmaze_api = tvmaze_api.clone();
        let rt = rt.clone();
        move || {
            let candidates = {
                let tree_guard = tree.read().unwrap();
                let matched = matched_store.get_matched_snapshot().unwrap_or_default();
                build_unmatched_candidates_from_tree(&tree_guard, &matched)
            };
            let Some(app) = weak.upgrade() else {
                return;
            };
            if app.get_metadata_busy() {
                return;
            }
            if candidates.is_empty() {
                toast::show(
                    &app,
                    ToastKind::Info,
                    "Nothing to scrape",
                    "All available media already has metadata.",
                );
                return;
            }
            app.set_metadata_busy(true);
            toast::show(
                &app,
                ToastKind::Info,
                "Scraper started",
                format!("Looking up metadata for {} items…", candidates.len()),
            );
            app.set_media_show_error_flash(false);
            app.set_media_show_success_flash(false);
            let weak = weak.clone();
            let metadata_api = metadata_api.clone();
            let tmdb_api = tmdb_api.clone();
            let tvmaze_api = tvmaze_api.clone();
            rt.spawn(async move {
                let summary =
                    fetch_metadata_candidates(candidates, metadata_api, tmdb_api, tvmaze_api).await;
                let success_text = summary.media_success_text();
                let error_text = summary.errors.first().cloned().unwrap_or_default();
                let had_success = summary.had_success();
                let had_errors = !summary.errors.is_empty();
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.set_metadata_busy(false);
                    app.invoke_metadata_criteria_changed();
                    if had_success {
                        app.set_media_show_success_flash(true);
                        app.set_media_success_flash_text(success_text.as_str().into());
                        toast::show(
                            &app,
                            ToastKind::Success,
                            "Metadata matches saved",
                            success_text.as_str(),
                        );
                    }
                    if !had_success && !had_errors {
                        toast::show(
                            &app,
                            ToastKind::Info,
                            "Scraper finished",
                            "No new metadata matches were found.",
                        );
                    }
                    if had_errors {
                        app.set_media_show_error_flash(true);
                        app.set_media_error_flash_text(error_text.as_str().into());
                        toast::show(
                            &app,
                            ToastKind::Error,
                            "Could not scrape unmatched media",
                            error_text.as_str(),
                        );
                    }
                    app.invoke_settings_refresh();
                    app.invoke_media_refresh();
                });
            });
        }
    });

    app.on_media_dismiss_error({
        let weak = weak.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                app.set_media_show_error_flash(false);
            }
        }
    });

    app.on_media_dismiss_success({
        let weak = weak.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                app.set_media_show_success_flash(false);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::file_state::FileStateEntry;

    fn sample_movie(file_id: &str, progress: f32) -> MediaItem {
        MediaItem {
            title: "Test Movie".into(),
            meta: "".into(),
            rating: "".into(),
            imdb_rating: "".into(),
            poster_loading: false,
            poster: Default::default(),
            backdrop: Default::default(),
            overview: "".into(),
            year_label: "".into(),
            stats_label: "".into(),
            genre_line: "".into(),
            resolution: "".into(),
            progress,
            is_tv: false,
            initials: "TM".into(),
            file_id: file_id.into(),
            added_at: "2024-01-01T00:00:00Z".into(),
        }
    }

    fn sample_show(file_id: &str) -> MediaItem {
        MediaItem {
            title: "Test Show".into(),
            meta: "".into(),
            rating: "".into(),
            imdb_rating: "".into(),
            poster_loading: false,
            poster: Default::default(),
            backdrop: Default::default(),
            overview: "".into(),
            year_label: "".into(),
            stats_label: "".into(),
            genre_line: "".into(),
            resolution: "".into(),
            progress: 0.5,
            is_tv: true,
            initials: "TS".into(),
            file_id: file_id.into(),
            added_at: "2024-06-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn artwork_loading_tracks_pending_requests_and_failed_retry_delay() {
        let mut state = ArtworkState::default();
        assert!(!state.is_loading(""));
        assert!(state.is_loading("/poster.jpg"));
        state.pending.insert("/poster.jpg".into());
        assert!(state.is_loading("/poster.jpg"));
        assert!(!state.can_queue("/poster.jpg"));
        state.pending.clear();
        state
            .failed
            .insert("/poster.jpg".into(), std::time::Instant::now());
        assert!(!state.is_loading("/poster.jpg"));
        state.failed.insert(
            "/poster.jpg".into(),
            std::time::Instant::now() - std::time::Duration::from_secs(61),
        );
        assert!(state.can_queue("/poster.jpg"));
    }

    #[test]
    fn completed_artwork_schedules_one_flush_per_batch() {
        let mut state = ArtworkState::default();
        state.pending.insert("/a.jpg".into());
        state.pending.insert("/b.jpg".into());
        assert!(state.complete("/a.jpg".into(), true));
        assert!(!state.complete("/b.jpg".into(), false));
        assert!(state.pending.is_empty());
        assert!(state.failed.contains_key("/b.jpg"));
        assert!(!state.failed.contains_key("/a.jpg"));
        assert_eq!(
            state.completed,
            vec!["/a.jpg".to_string(), "/b.jpg".to_string()]
        );
        state.completed.clear();
        state.flush_scheduled = false;
        assert!(state.complete("/c.jpg".into(), true));
    }

    #[test]
    fn bounded_lru_evicts_least_recently_used_and_stale_entries() {
        let stamp = (None, 1);
        let mut lru = BoundedLru::new(2);
        lru.insert(PathBuf::from("a"), stamp, "A");
        lru.insert(PathBuf::from("b"), stamp, "B");
        assert_eq!(lru.get(Path::new("a"), stamp), Some("A"));
        lru.insert(PathBuf::from("c"), stamp, "C");
        assert_eq!(lru.get(Path::new("b"), stamp), None);
        assert_eq!(lru.get(Path::new("a"), stamp), Some("A"));
        assert_eq!(lru.get(Path::new("c"), stamp), Some("C"));
        // A changed file (new size or mtime) is decoded again.
        assert_eq!(lru.get(Path::new("c"), (None, 2)), None);
        assert_eq!(lru.get(Path::new("c"), stamp), None);
    }

    #[test]
    fn tree_fingerprint_tracks_parser_inputs() {
        use crate::putio::types::PutIoFile;
        let tree = |name: &str| DirectoryNode {
            files: vec![PutIoFile {
                id: 7,
                name: name.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let fingerprint = |node: &DirectoryNode| {
            let mut hasher = std::hash::DefaultHasher::new();
            scan_tree(node, &mut HashSet::new(), &mut HashMap::new(), &mut hasher);
            hasher.finish()
        };
        assert_eq!(
            fingerprint(&tree("Show.S01E01.mkv")),
            fingerprint(&tree("Show.S01E01.mkv"))
        );
        assert_ne!(
            fingerprint(&tree("Show.S01E01.mkv")),
            fingerprint(&tree("Show.S01E02.mkv"))
        );
    }

    #[test]
    fn artwork_urls_support_both_http_schemes_without_using_urls_as_paths() {
        for url in [
            "http://example.com/poster.jpg",
            "https://example.com/poster.jpg",
        ] {
            assert_eq!(artwork_url(url, "w342"), url);
            let filename = artwork_filename(url).unwrap();
            assert!(filename.starts_with("remote-"));
            assert!(!filename.contains('/'));
        }
        assert_eq!(
            artwork_url("/poster.jpg", "w342"),
            "https://image.tmdb.org/t/p/w342/poster.jpg"
        );
        assert!(artwork_filename("").is_none());
        assert!(artwork_filename("../poster.jpg").is_none());
    }

    #[test]
    fn movie_is_watched_when_played_flag_set() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "42".to_string(),
            FileStateEntry {
                played: true,
                ..Default::default()
            },
        );
        assert!(movie_is_watched("42", &entries));
        assert!(!movie_is_watched("99", &entries));
    }

    #[test]
    fn series_is_watched_only_when_all_episodes_complete() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "1".to_string(),
            FileStateEntry {
                played: true,
                ..Default::default()
            },
        );
        entries.insert("2".to_string(), FileStateEntry::default());
        let ids = vec!["1".to_string(), "2".to_string()];
        assert!(!series_is_watched(&ids, &entries));
        entries.insert(
            "2".to_string(),
            FileStateEntry {
                played: true,
                ..Default::default()
            },
        );
        assert!(series_is_watched(&ids, &entries));
    }

    #[test]
    fn media_matches_unwatched_excludes_completed_movie() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "42".to_string(),
            FileStateEntry {
                played: true,
                ..Default::default()
            },
        );
        let item = sample_movie("42", 1.0);
        assert!(!media_matches(&item, "", 3, &entries, &HashMap::new()));
        let unwatched = sample_movie("99", 0.0);
        assert!(media_matches(&unwatched, "", 3, &entries, &HashMap::new()));
    }

    #[test]
    fn media_matches_type_filters() {
        let entries = BTreeMap::new();
        let tv = sample_show("tv:1");
        let movie = sample_movie("1", 0.0);
        assert!(!media_matches(&tv, "", 1, &entries, &HashMap::new()));
        assert!(media_matches(&movie, "", 1, &entries, &HashMap::new()));
        assert!(!media_matches(&movie, "", 2, &entries, &HashMap::new()));
        assert!(media_matches(&tv, "", 2, &entries, &HashMap::new()));
    }

    #[test]
    fn sort_media_items_by_added_at_newest_first() {
        let mut items = vec![
            sample_movie("1", 0.0),
            MediaItem {
                added_at: "2025-01-01T00:00:00Z".into(),
                ..sample_movie("2", 0.0)
            },
        ];
        sort_media_items(&mut items, 1);
        assert_eq!(items[0].file_id.as_str(), "2");
        assert_eq!(items[1].file_id.as_str(), "1");
    }
}
