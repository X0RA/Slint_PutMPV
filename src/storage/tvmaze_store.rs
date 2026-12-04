use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::tmdb_store::CacheEntry;
use super::{config_dir, read_json_or_quarantine, write_atomic_compact};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TVMazeCache {
    #[serde(default)]
    pub data: HashMap<String, CacheEntry>,
}

#[derive(Debug)]
pub struct TVMazeStore {
    path: PathBuf,
    access: Mutex<TVMazeCache>,
}

impl TVMazeStore {
    #[cfg(test)]
    pub(crate) fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            access: Mutex::default(),
        }
    }

    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("tvmaze.json");
        let data = read_json_or_quarantine(&path)?;
        if !path.exists() {
            write_atomic_compact(&path, &data)?;
        }
        Ok(Self {
            path,
            access: Mutex::new(data),
        })
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn get_cached_data(&self, key: &str) -> Option<Value> {
        let cache = self.access.lock().unwrap();
        cache.data.get(key).map(|e| e.data.clone())
    }

    pub fn set_cached_data(&self, key: &str, data: Value) -> Result<()> {
        let mut guard = self.access.lock().unwrap();
        let mut cache = guard.clone();
        cache.data.insert(key.to_string(), CacheEntry { data });
        write_atomic_compact(&self.path, &cache)?;
        *guard = cache;
        Ok(())
    }

    pub fn get_cache_snapshot(&self) -> Result<TVMazeCache> {
        Ok(self.access.lock().unwrap().clone())
    }

    pub fn clear_cache(&self) -> Result<()> {
        let mut guard = self.access.lock().unwrap();
        let empty = TVMazeCache::default();
        write_atomic_compact(&self.path, &empty)?;
        *guard = empty;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn clear_show_cache(&self, show_id: i32) -> Result<()> {
        let mut guard = self.access.lock().unwrap();
        let mut cache = guard.clone();
        let prefix = format!("show_{show_id}_");
        cache.data.retain(|key, _| !key.starts_with(&prefix));
        write_atomic_compact(&self.path, &cache)?;
        *guard = cache;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clear_show_cache_removes_only_show_keys() {
        let dir = tempfile_path("tvmaze_store_clear");
        let store = TVMazeStore {
            path: dir.join("tvmaze.json"),
            access: Mutex::default(),
        };
        store
            .set_cached_data("show_10_details", json!({"id": 10}))
            .unwrap();
        store
            .set_cached_data("show_10_seasons", json!([{"id": 1}]))
            .unwrap();
        store
            .set_cached_data("season_99_episodes", json!([{"id": 2}]))
            .unwrap();

        store.clear_show_cache(10).unwrap();

        assert!(store.get_cached_data("show_10_details").is_none());
        assert!(store.get_cached_data("show_10_seasons").is_none());
        assert!(store.get_cached_data("season_99_episodes").is_some());
    }

    fn tempfile_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("putmpv_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}
