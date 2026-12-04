use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, read_json_or_quarantine, write_atomic_compact};

/// IMDb rating for one title. `rating` is `None` when IMDb has no votes for it.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ImdbRating {
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub votes: Option<u64>,
    #[serde(default)]
    pub fetched_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ImdbCache {
    #[serde(default)]
    pub ratings: HashMap<String, ImdbRating>,
}

#[derive(Debug)]
pub struct ImdbStore {
    path: PathBuf,
    access: Mutex<ImdbCache>,
}

impl ImdbStore {
    #[cfg(test)]
    pub(crate) fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            access: Mutex::default(),
        }
    }

    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("imdb.json");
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

    pub fn get_cache_snapshot(&self) -> Result<ImdbCache> {
        Ok(self.access.lock().unwrap().clone())
    }

    pub fn set_ratings(&self, ratings: HashMap<String, ImdbRating>) -> Result<()> {
        if ratings.is_empty() {
            return Ok(());
        }
        let mut guard = self.access.lock().unwrap();
        let mut cache = guard.clone();
        cache.ratings.extend(ratings);
        write_atomic_compact(&self.path, &cache)?;
        *guard = cache;
        Ok(())
    }

    pub fn clear_cache(&self) -> Result<()> {
        let mut guard = self.access.lock().unwrap();
        let empty = ImdbCache::default();
        write_atomic_compact(&self.path, &empty)?;
        *guard = empty;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_ratings_merges_with_existing_entries() {
        let dir = std::env::temp_dir().join(format!("putmpv_imdb_store_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ImdbStore::at_path(dir.join("imdb.json"));
        let rating = |r: f64| ImdbRating {
            rating: Some(r),
            votes: Some(10),
            fetched_at: 1,
        };
        store
            .set_ratings(HashMap::from([("tt1".to_string(), rating(7.0))]))
            .unwrap();
        store
            .set_ratings(HashMap::from([("tt2".to_string(), rating(8.0))]))
            .unwrap();
        let cache = store.get_cache_snapshot().unwrap();
        assert_eq!(cache.ratings["tt1"].rating, Some(7.0));
        assert_eq!(cache.ratings["tt2"].rating, Some(8.0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
