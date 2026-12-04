use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, read_json_or_quarantine, write_atomic_compact};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct MatchedData {
    #[serde(default)]
    pub movies: HashMap<String, i32>,
    #[serde(default)]
    pub tv: HashMap<String, i32>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tv_source: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub movie_scraped_at: HashMap<String, i64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tv_scraped_at: HashMap<String, i64>,
}

#[derive(Debug, Default)]
struct CachedMatched {
    data: MatchedData,
    mtime: Option<SystemTime>,
}

#[derive(Debug)]
pub struct MatchedStore {
    path: PathBuf,
    access: Mutex<CachedMatched>,
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

impl MatchedStore {
    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("matched.json");
        let data = read_json_or_quarantine(&path)?;
        if !path.exists() {
            write_atomic_compact(&path, &data)?;
        }
        let mtime = file_mtime(&path);
        Ok(Self {
            path,
            access: Mutex::new(CachedMatched { data, mtime }),
        })
    }

    fn reload_if_changed(&self, cached: &mut CachedMatched) -> Result<()> {
        let current = file_mtime(&self.path);
        if current.is_some() && current != cached.mtime {
            cached.data = read_json_or_quarantine(&self.path)?;
            cached.mtime = current;
        }
        Ok(())
    }

    fn mutate(&self, f: impl FnOnce(&mut MatchedData)) -> Result<()> {
        let mut guard = self.access.lock().unwrap();
        self.reload_if_changed(&mut guard)?;
        let mut data = guard.data.clone();
        f(&mut data);
        write_atomic_compact(&self.path, &data)?;
        guard.data = data;
        guard.mtime = file_mtime(&self.path);
        Ok(())
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn insert_movie(&self, file_id: &str, movie_id: i32) -> Result<()> {
        self.mutate(|data| {
            data.movies.insert(file_id.to_string(), movie_id);
            data.movie_scraped_at
                .insert(file_id.to_string(), now_unix_millis());
        })
    }

    pub fn insert_tv_with_source(
        &self,
        file_id: &str,
        episode_id: i32,
        source: &str,
    ) -> Result<()> {
        self.mutate(|data| {
            data.tv.insert(file_id.to_string(), episode_id);
            data.tv_source
                .insert(file_id.to_string(), source.to_string());
            data.tv_scraped_at
                .insert(file_id.to_string(), now_unix_millis());
        })
    }

    pub fn delete_movie(&self, file_id: &str) -> Result<()> {
        self.mutate(|data| {
            data.movies.remove(file_id);
            data.movie_scraped_at.remove(file_id);
        })
    }

    pub fn delete_tv(&self, file_id: &str) -> Result<()> {
        self.mutate(|data| {
            data.tv.remove(file_id);
            data.tv_source.remove(file_id);
            data.tv_scraped_at.remove(file_id);
        })
    }

    pub fn get_matched_snapshot(&self) -> Result<MatchedData> {
        let mut guard = self.access.lock().unwrap();
        self.reload_if_changed(&mut guard)?;
        Ok(guard.data.clone())
    }

    pub fn clear(&self) -> Result<()> {
        let mut guard = self.access.lock().unwrap();
        let empty = MatchedData::default();
        write_atomic_compact(&self.path, &empty)?;
        guard.data = empty;
        guard.mtime = file_mtime(&self.path);
        Ok(())
    }
}

fn now_unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_matches_are_not_lost() {
        let dir = tempfile_path("matched_concurrent");
        let store = std::sync::Arc::new(MatchedStore {
            path: dir.join("matched.json"),
            access: Mutex::default(),
        });
        let threads: Vec<_> = (1..=16)
            .map(|id| {
                let store = store.clone();
                std::thread::spawn(move || store.insert_movie(&id.to_string(), id).unwrap())
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(store.get_matched_snapshot().unwrap().movies.len(), 16);
    }

    #[test]
    fn insert_and_delete_matches() {
        let dir = tempfile_path("matched_store_insert");
        let store = MatchedStore {
            path: dir.join("matched.json"),
            access: Mutex::default(),
        };

        store.insert_movie("10", 100).unwrap();
        store.insert_tv_with_source("20", 200, "tvmaze").unwrap();
        let data = store.get_matched_snapshot().unwrap();
        assert_eq!(data.movies["10"], 100);
        assert_eq!(data.tv["20"], 200);
        assert_eq!(data.tv_source["20"], "tvmaze");
        assert!(data.movie_scraped_at["10"] > 0);
        assert!(data.tv_scraped_at["20"] > 0);

        store.delete_movie("10").unwrap();
        store.delete_tv("20").unwrap();
        let data = store.get_matched_snapshot().unwrap();
        assert!(data.movies.is_empty());
        assert!(data.tv.is_empty());
        assert!(data.tv_source.is_empty());
    }

    fn tempfile_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("putmpv_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}
