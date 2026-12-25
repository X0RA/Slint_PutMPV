//! Finds downloaded copies of put.io files in the library folder.
//!
//! The files on disk are the only truth. `library_index.json` merely remembers which file was
//! which, so most lookups cost a single `stat`; without it everything is found again by scanning.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::putio::types::{DirectoryNode, PutIoFile};
use crate::storage::config::ConfigStore;
use crate::storage::{read_json_or_quarantine, write_atomic_compact};
use crate::subtitles;

/// Unfinished downloads live in here, inside the library so that finishing one is a rename.
pub const WORK_DIR: &str = ".putmpv";
const MAX_DEPTH: usize = 32;
/// Below this the quick hash does not cover the file, so the whole of it is compared.
const QUICK_HASH_MIN: u64 = 131_072;

/// The put.io file a local copy is wanted for.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub file_id: u64,
    pub size: u64,
    pub crc32: Option<String>,
    /// Where a download of it would go, relative to the library.
    pub rel: PathBuf,
}

impl Wanted {
    pub fn new(file: &PutIoFile, folders: &[String]) -> Self {
        Self {
            file_id: file.id,
            size: file.size,
            crc32: file.crc32.clone(),
            rel: relative_path(folders, &file.name),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lookup {
    Found(PathBuf),
    /// Files of exactly the right size that still have to be compared.
    Maybe(Vec<PathBuf>),
    Missing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    file_id: u64,
    size: u64,
    modified_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crc32: Option<String>,
    /// Compared with put.io, rather than just having the right place and size.
    #[serde(default)]
    verified: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    files: BTreeMap<String, Entry>,
}

pub struct Library {
    config: Arc<ConfigStore>,
    path: PathBuf,
    index: Mutex<Index>,
    on_device: RwLock<HashSet<u64>>,
    revision: AtomicU64,
}

impl Library {
    pub fn load(config: Arc<ConfigStore>, path: PathBuf) -> Result<Self> {
        let index: Index = read_json_or_quarantine(&path)?;
        let library = Self {
            config,
            path,
            index: Mutex::new(index),
            on_device: RwLock::default(),
            revision: AtomicU64::new(1),
        };
        library.publish(&library.index.lock().unwrap(), None);
        Ok(library)
    }

    pub fn root(&self) -> Option<PathBuf> {
        self.config.library_dir()
    }

    /// Changes whenever `is_on_device` may answer differently.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn is_on_device(&self, file_id: u64) -> bool {
        self.on_device.read().unwrap().contains(&file_id)
    }

    fn publish(&self, index: &Index, also: Option<&HashSet<u64>>) {
        let mut ids: HashSet<u64> = match self.root() {
            Some(root) => index
                .files
                .iter()
                .filter(|(path, _)| Path::new(path).starts_with(&root))
                .map(|(_, entry)| entry.file_id)
                .collect(),
            None => HashSet::new(),
        };
        ids.extend(also.into_iter().flatten());
        let mut current = self.on_device.write().unwrap();
        if *current != ids {
            *current = ids;
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn save(&self, index: &Index) {
        if let Err(err) = write_atomic_compact(&self.path, index) {
            warn!("could not save the library index: {err:#}");
        }
    }

    /// Remember that `path` is a copy of this file.
    pub fn record(&self, path: &Path, wanted: &Wanted) {
        self.insert(path, wanted, true);
    }

    fn insert(&self, path: &Path, wanted: &Wanted, verified: bool) {
        let (Some(key), Some(modified_ms)) = (path.to_str(), modified_ms(path)) else {
            return;
        };
        let mut index = self.index.lock().unwrap();
        index.files.insert(
            key.to_owned(),
            Entry {
                file_id: wanted.file_id,
                size: wanted.size,
                modified_ms,
                crc32: wanted.crc32.clone(),
                verified,
            },
        );
        self.save(&index);
        self.publish(&index, None);
    }

    /// A copy already known by put.io file ID. Works for files that are gone from put.io.
    pub fn known_copy(&self, file_id: u64) -> Option<PathBuf> {
        let root = self.root()?;
        let index = self.index.lock().unwrap();
        index
            .files
            .iter()
            .find(|(path, entry)| {
                entry.file_id == file_id
                    && Path::new(path).starts_with(&root)
                    && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == entry.size)
            })
            .map(|(path, _)| PathBuf::from(path))
    }

    /// Look for a copy without using the network. Touches the disk, so not for the UI thread.
    pub fn lookup(&self, wanted: &Wanted) -> Lookup {
        let Some(root) = self.root() else {
            return Lookup::Missing;
        };
        if wanted.size == 0 {
            return Lookup::Missing;
        }
        let known = {
            let index = self.index.lock().unwrap();
            index
                .files
                .iter()
                .filter(|(path, entry)| {
                    let same_crc = same_crc(&entry.crc32, &wanted.crc32);
                    entry.verified
                        && entry.size == wanted.size
                        && same_crc != Some(false)
                        && (entry.file_id == wanted.file_id || same_crc == Some(true))
                        && Path::new(path).starts_with(&root)
                })
                .map(|(path, entry)| (PathBuf::from(path), entry.modified_ms))
                .collect::<Vec<_>>()
        };
        for (path, modified) in known {
            let unchanged = std::fs::metadata(&path)
                .is_ok_and(|m| m.is_file() && m.len() == wanted.size)
                && modified_ms(&path) == Some(modified);
            if unchanged {
                return Lookup::Found(path);
            }
        }
        let mut matches = Vec::new();
        scan(&root, 0, wanted.size, &mut matches);
        if matches.is_empty() {
            return Lookup::Missing;
        }
        // The mirrored location is the likeliest.
        let expected = root.join(&wanted.rel);
        matches.sort_by_key(|path| *path != expected);
        Lookup::Maybe(matches)
    }

    /// Decide which candidate, if any, is the wanted file.
    ///
    /// `url` is put.io's stream to compare with. Without a connection only a file of the right
    /// size in the mirrored location, or with the same name, is trusted.
    pub async fn confirm(
        self: &Arc<Self>,
        wanted: &Wanted,
        candidates: Vec<PathBuf>,
        url: Option<&str>,
    ) -> Option<PathBuf> {
        let remote = match url {
            Some(url) if wanted.size >= QUICK_HASH_MIN => remote_hash(url, wanted.size).await,
            _ => None,
        };
        let library = self.clone();
        let wanted = wanted.clone();
        tokio::task::spawn_blocking(move || {
            let small_crc = wanted
                .crc32
                .as_deref()
                .and_then(parse_crc32)
                .filter(|_| wanted.size < QUICK_HASH_MIN);
            if remote.is_none() && small_crc.is_none() {
                let root = library.root()?;
                return candidates.into_iter().find(|path| {
                    *path == root.join(&wanted.rel) || path.file_name() == wanted.rel.file_name()
                });
            }
            let found = candidates.into_iter().find(|path| match &remote {
                Some(remote) => {
                    subtitles::compute_local_hash(path).is_ok_and(|local| local == *remote)
                }
                None => std::fs::read(path).is_ok_and(|b| Some(crc32fast::hash(&b)) == small_crc),
            })?;
            library.record(&found, &wanted);
            Some(found)
        })
        .await
        .ok()
        .flatten()
    }

    /// Whether downloading this file would only produce what is already there.
    pub fn already_has(&self, wanted: &Wanted) -> bool {
        match self.lookup(wanted) {
            Lookup::Found(_) => true,
            Lookup::Missing => false,
            Lookup::Maybe(candidates) => {
                let Some(root) = self.root() else {
                    return false;
                };
                let expected = root.join(&wanted.rel);
                let found = candidates.into_iter().find(|path| {
                    match wanted.crc32.as_deref().and_then(parse_crc32) {
                        Some(crc) => file_crc32(path).is_ok_and(|local| local == crc),
                        None => *path == expected,
                    }
                });
                if let Some(path) = &found {
                    self.insert(path, wanted, wanted.crc32.is_some());
                }
                found.is_some()
            }
        }
    }

    /// Bring the index in line with the disk, and adopt files that sit where a download of a
    /// put.io file would have gone. Runs in the background.
    pub fn refresh(&self, tree: &DirectoryNode) {
        let Some(root) = self.root().filter(|root| root.is_dir()) else {
            self.publish(&Index::default(), None);
            return;
        };
        let mut wanted = Vec::new();
        collect(tree, &mut Vec::new(), &mut wanted);

        let mut index = self.index.lock().unwrap();
        let before = index.files.len();
        index.files.retain(|path, entry| {
            !Path::new(path).starts_with(&root)
                || std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == entry.size)
        });
        let mut changed = index.files.len() != before;
        let mut by_crc = HashSet::new();
        for entry in index.files.values().filter(|e| e.verified) {
            if let Some(crc) = entry.crc32.as_deref().and_then(parse_crc32) {
                by_crc.insert((entry.size, crc));
            }
        }
        let mut same_content = HashSet::new();
        for file in &wanted {
            let known = file
                .crc32
                .as_deref()
                .and_then(parse_crc32)
                .is_some_and(|crc| by_crc.contains(&(file.size, crc)));
            if known {
                same_content.insert(file.file_id);
                continue;
            }
            let path = root.join(&file.rel);
            let Some(key) = path.to_str() else { continue };
            if file.size == 0 || index.files.contains_key(key) {
                continue;
            }
            if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == file.size) {
                continue;
            }
            index.files.insert(
                key.to_owned(),
                Entry {
                    file_id: file.file_id,
                    size: file.size,
                    modified_ms: modified_ms(&path).unwrap_or(0),
                    crc32: file.crc32.clone(),
                    verified: false,
                },
            );
            changed = true;
        }
        if changed {
            self.save(&index);
        }
        self.publish(&index, Some(&same_content));
    }

    /// Delete a local copy and the folders it leaves empty. put.io is not involved.
    pub fn delete_copy(&self, path: &Path) -> std::io::Result<()> {
        let root = self
            .root()
            .filter(|root| path.starts_with(root) && path != root)
            .ok_or_else(|| std::io::Error::other("the file is not in the library folder"))?;
        match std::fs::remove_file(path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
        let mut dir = path.parent();
        while let Some(current) = dir.filter(|d| *d != root && d.starts_with(&root)) {
            // Fails, as it should, once a folder still has something in it.
            if std::fs::remove_dir(current).is_err() {
                break;
            }
            dir = current.parent();
        }
        let mut index = self.index.lock().unwrap();
        if let Some(key) = path.to_str() {
            index.files.remove(key);
        }
        self.save(&index);
        self.publish(&index, None);
        Ok(())
    }
}

async fn remote_hash(url: &str, size: u64) -> Option<String> {
    let client = subtitles::http_client().ok()?;
    let hash = subtitles::compute_remote_hash(&client, url, size);
    tokio::time::timeout(Duration::from_secs(6), hash)
        .await
        .ok()?
        .ok()
}

fn collect(node: &DirectoryNode, folders: &mut Vec<String>, out: &mut Vec<Wanted>) {
    out.extend(node.files.iter().map(|file| Wanted::new(file, folders)));
    for child in &node.children {
        folders.push(
            child
                .file
                .as_ref()
                .map_or(String::new(), |f| f.name.clone()),
        );
        collect(child, folders, out);
        folders.pop();
    }
}

fn scan(dir: &Path, depth: usize, size: u64, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Follows links, so a library may be spread over several disks.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if depth < MAX_DEPTH && entry.file_name() != WORK_DIR {
                scan(&path, depth + 1, size, out);
            }
        } else if meta.is_file() && meta.len() == size {
            out.push(path);
        }
    }
}

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_millis() as u64)
}

pub fn parse_crc32(hex: &str) -> Option<u32> {
    u32::from_str_radix(hex.trim(), 16).ok()
}

/// `None` when either side is unknown.
fn same_crc(a: &Option<String>, b: &Option<String>) -> Option<bool> {
    Some(parse_crc32(a.as_deref()?)? == parse_crc32(b.as_deref()?)?)
}

fn file_crc32(path: &Path) -> std::io::Result<u32> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0; 1024 * 1024];
    let mut hasher = crc32fast::Hasher::new();
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hasher.finalize()),
            n => hasher.update(&buffer[..n]),
        }
    }
}

/// Mirror a put.io location below the library folder.
pub fn relative_path(folders: &[String], name: &str) -> PathBuf {
    let mut path: PathBuf = folders.iter().map(|f| safe_name(f)).collect();
    path.push(safe_name(name));
    debug_assert!(path.components().all(|c| matches!(c, Component::Normal(_))));
    path
}

/// Make a put.io name usable as a single file name on every system, so a library on an external
/// or network drive works everywhere. It can never climb out of the library.
fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let mut cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_owned();
    if cleaned.len() > 240 {
        let extension = cleaned
            .rfind('.')
            .map(|dot| cleaned[dot..].to_owned())
            .filter(|ext| ext.len() <= 16)
            .unwrap_or_default();
        let mut keep = 240 - extension.len();
        while !cleaned.is_char_boundary(keep) {
            keep -= 1;
        }
        cleaned.truncate(keep);
        cleaned.push_str(&extension);
    }
    let stem = cleaned.split('.').next().unwrap_or("").to_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| n.len() == 1 && n.chars().all(|c| c.is_ascii_digit()))
    };
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || numbered("COM")
        || numbered("LPT");
    if cleaned.is_empty() || reserved || cleaned.eq_ignore_ascii_case(WORK_DIR) {
        cleaned.insert(0, '_');
    }
    cleaned
}

/// `movie.mkv` → `movie (1).mkv`.
pub fn numbered(path: &Path, n: usize) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name = match path.extension() {
        Some(ext) => format!("{stem} ({n}).{}", ext.to_string_lossy()),
        None => format!("{stem} ({n})"),
    };
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        library: Arc<Library>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir(&root).unwrap();
        let config = Arc::new(ConfigStore::for_test(dir.path().join("config.json")));
        config.set_library_dir(&root).unwrap();
        let library = Library::load(config, dir.path().join("index.json")).unwrap();
        Fixture {
            dir,
            library: Arc::new(library),
        }
    }

    impl Fixture {
        fn put(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let path = self.dir.path().join("library").join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    fn file(id: u64, name: &str, bytes: &[u8]) -> PutIoFile {
        PutIoFile {
            id,
            name: name.into(),
            size: bytes.len() as u64,
            crc32: Some(format!("{:08x}", crc32fast::hash(bytes))),
            ..Default::default()
        }
    }

    #[test]
    fn names_stay_inside_the_library() {
        let rel = relative_path(&["..".into(), "a/b".into(), "".into()], "../../etc/passwd");
        assert_eq!(rel, Path::new("_/a_b/_/.._.._etc_passwd"));
        assert_eq!(
            safe_name("Movie: The \"Best\"?.mkv"),
            "Movie_ The _Best__.mkv"
        );
        assert_eq!(safe_name("nul.txt"), "_nul.txt");
        assert_eq!(safe_name("Community"), "Community");
        assert_eq!(safe_name("folder. "), "folder");
        assert_eq!(safe_name(".putmpv"), "_.putmpv");
        let long = safe_name(&format!("{}.mkv", "é".repeat(300)));
        assert!(long.len() <= 240 && long.ends_with(".mkv"));
    }

    #[test]
    fn recorded_copies_are_found_until_they_change() {
        let f = fixture();
        let path = f.put("Shows/a.mkv", b"episode one");
        let wanted = Wanted::new(&file(7, "a.mkv", b"episode one"), &["Shows".into()]);
        f.library.record(&path, &wanted);
        assert!(f.library.is_on_device(7));
        assert_eq!(f.library.lookup(&wanted), Lookup::Found(path.clone()));

        // The same content under a new ID, as after adding a torrent again.
        let again = Wanted {
            file_id: 8,
            ..wanted.clone()
        };
        assert_eq!(f.library.lookup(&again), Lookup::Found(path.clone()));

        // Replaced on put.io by something of the same size.
        let other = Wanted::new(&file(7, "a.mkv", b"episode two"), &["Shows".into()]);
        assert!(matches!(f.library.lookup(&other), Lookup::Maybe(_)));

        std::fs::write(&path, b"cut").unwrap();
        assert_eq!(f.library.lookup(&wanted), Lookup::Missing);
    }

    #[tokio::test]
    async fn a_lost_index_and_a_moved_file_are_recovered_by_scanning() {
        let f = fixture();
        let moved = f.put("Elsewhere/renamed.bin", b"same bytes");
        f.put("Shows/decoy.mkv", b"wrong byte");
        let wanted = Wanted::new(&file(7, "a.mkv", b"same bytes"), &["Shows".into()]);
        let Lookup::Maybe(candidates) = f.library.lookup(&wanted) else {
            panic!("expected candidates");
        };
        assert_eq!(candidates.len(), 2);
        let found = f.library.confirm(&wanted, candidates, None).await;
        assert_eq!(found, Some(moved.clone()));
        assert_eq!(f.library.lookup(&wanted), Lookup::Found(moved));
    }

    #[tokio::test]
    async fn offline_only_the_mirrored_place_or_name_is_trusted() {
        let f = fixture();
        let big = vec![1u8; QUICK_HASH_MIN as usize];
        let stranger = f.put("x/other.mkv", &big);
        let wanted = Wanted::new(&file(7, "a.mkv", &big), &["Shows".into()]);
        let found = f
            .library
            .confirm(&wanted, vec![stranger.clone()], None)
            .await;
        assert_eq!(found, None);
        let mirrored = f.put("Shows/a.mkv", &big);
        let found = f
            .library
            .confirm(&wanted, vec![stranger, mirrored.clone()], None)
            .await;
        assert_eq!(found, Some(mirrored));
    }

    #[test]
    fn already_has_compares_contents() {
        let f = fixture();
        f.put("a.mkv", b"one one");
        let folders: [String; 0] = [];
        assert!(f
            .library
            .already_has(&Wanted::new(&file(1, "a.mkv", b"one one"), &folders)));
        assert!(!f
            .library
            .already_has(&Wanted::new(&file(2, "a.mkv", b"two two"), &folders)));
    }

    #[test]
    fn refresh_adopts_mirrored_files_and_forgets_deleted_ones() {
        let f = fixture();
        let path = f.put("Shows/a.mkv", b"episode");
        f.put(&format!("{WORK_DIR}/9.part"), b"partial");
        let tree = DirectoryNode {
            children: vec![DirectoryNode {
                file: Some(PutIoFile {
                    id: 1,
                    name: "Shows".into(),
                    ..Default::default()
                }),
                files: vec![file(7, "a.mkv", b"episode")],
                ..Default::default()
            }],
            ..Default::default()
        };
        f.library.refresh(&tree);
        assert!(f.library.is_on_device(7));
        assert_eq!(f.library.known_copy(7), Some(path.clone()));
        std::fs::remove_file(path).unwrap();
        f.library.refresh(&tree);
        assert!(!f.library.is_on_device(7));
    }

    #[test]
    fn deleting_a_copy_tidies_empty_folders_only() {
        let f = fixture();
        let one = f.put("Shows/S1/a.mkv", b"a");
        let two = f.put("Shows/b.mkv", b"b");
        f.library.delete_copy(&one).unwrap();
        assert!(!one.parent().unwrap().exists());
        assert!(two.exists());
        f.library.delete_copy(&two).unwrap();
        assert!(f.library.root().unwrap().is_dir());
        let outside = f.dir.path().join("config.json");
        assert!(f.library.delete_copy(&outside).is_err());
        assert!(outside.exists());
    }
}
