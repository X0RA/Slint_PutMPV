use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{de::DeserializeOwned, Serialize};

pub mod config;
pub mod file_state;
pub mod files_store;
pub mod imdb_store;
pub mod matched_store;
pub mod tmdb_store;
pub mod track_prefs;
pub mod tvmaze_store;
pub mod watchlist_store;

pub fn config_dir() -> Result<PathBuf> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    cached_directory(&DIR, || {
        let dirs = ProjectDirs::from("io", "putmpv", "PutMPV")
            .context("could not determine platform config directory")?;
        Ok(dirs.config_dir().to_path_buf())
    })
}

pub fn poster_cache_dir() -> Result<PathBuf> {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    cached_directory(&DIR, || Ok(config_dir()?.join("posters")))
}

fn cached_directory(
    cache: &OnceLock<PathBuf>,
    resolve: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    static INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(path) = cache.get() {
        return Ok(path.clone());
    }
    let path = resolve()?;
    let _guard = INIT.lock().unwrap();
    if let Some(path) = cache.get() {
        return Ok(path.clone());
    }
    std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
    Ok(cache.get_or_init(|| path).clone())
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.is_empty() => Ok(None),
        Ok(bytes) => {
            let v = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            Ok(Some(v))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn write_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_bytes(path, &serde_json::to_vec_pretty(value)?)
}

pub fn write_atomic_compact<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_bytes(path, &serde_json::to_vec(value)?)
}

pub(crate) fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("persisting {}", path.display()))?;
    Ok(())
}

pub fn read_json_or_quarantine<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match read_json(path) {
        Ok(value) => Ok(value.unwrap_or_default()),
        Err(err) if err.downcast_ref::<serde_json::Error>().is_some() => {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            let mut backup = path.as_os_str().to_owned();
            backup.push(format!(".corrupt.{timestamp}"));
            std::fs::rename(path, &backup)?;
            tracing::warn!(
                "invalid JSON in {} moved to {:?}: {err:#}",
                path.display(),
                backup
            );
            Ok(T::default())
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn corrupt_data_is_preserved_before_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        std::fs::write(&path, b"{").unwrap();
        assert!(read_json_or_quarantine::<Vec<String>>(&path)
            .unwrap()
            .is_empty());
        let backup = dir.path().read_dir().unwrap().next().unwrap().unwrap();
        assert!(backup
            .file_name()
            .to_string_lossy()
            .starts_with("cache.json.corrupt."));
        assert_eq!(std::fs::read(backup.path()).unwrap(), b"{");
        write_atomic_compact(&path, &vec![1]).unwrap();
        assert_eq!(read_json_or_quarantine::<Vec<i32>>(&path).unwrap(), [1]);
    }
}
