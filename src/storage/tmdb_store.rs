use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{config_dir, read_json_or_quarantine, write_atomic_compact, write_bytes};

/// Changes made within this window share one rewrite of the cache file.
const WRITE_DELAY: Duration = Duration::from_millis(500);
/// How many guest stars, and how many crew, an episode row can show.
pub const EPISODE_PEOPLE: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheEntry {
    pub data: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TMDBCache {
    #[serde(default)]
    pub movies: HashMap<String, HashMap<String, CacheEntry>>,
    #[serde(default)]
    pub tv: HashMap<String, HashMap<String, CacheEntry>>,
}

#[derive(Debug)]
pub struct TMDBStore {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    path: PathBuf,
    access: Mutex<TMDBCache>,
    /// Memory is ahead of the file.
    dirty: AtomicBool,
    /// Serializes file writes, so an older copy never replaces a newer one.
    writing: Mutex<()>,
}

impl Shared {
    fn write_if_dirty(&self) -> Result<()> {
        let _writing = self.writing.lock().unwrap();
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        self.write()
    }

    /// Call with `writing` held. The cache is only locked while it is encoded.
    fn write(&self) -> Result<()> {
        let bytes = serde_json::to_vec(&*self.access.lock().unwrap())?;
        write_bytes(&self.path, &bytes)
    }
}

impl TMDBStore {
    pub fn load() -> Result<Self> {
        Self::open(config_dir()?.join("tmdb.json"))
    }

    fn open(path: PathBuf) -> Result<Self> {
        let mut data: TMDBCache = read_json_or_quarantine(&path)?;
        // Caches saved by earlier versions hold every episode's full cast list.
        let mut trimmed = false;
        for entries in data.tv.values_mut() {
            for (cache_key, entry) in entries {
                if cache_key.starts_with("season_") {
                    trimmed |= trim_season(&mut entry.data);
                }
            }
        }
        if trimmed || !path.exists() {
            write_atomic_compact(&path, &data)?;
        }
        Ok(Self {
            shared: Arc::new(Shared {
                path,
                access: Mutex::new(data),
                dirty: AtomicBool::new(false),
                writing: Mutex::new(()),
            }),
        })
    }

    pub fn path(&self) -> PathBuf {
        self.shared.path.clone()
    }

    pub fn get_cached_data(&self, key: &str) -> Option<Value> {
        let cache = self.shared.access.lock().unwrap();
        let (media_type, id, cache_key) = split_tmdb_key(key).ok()?;
        match media_type {
            "movie" => cache.movies.get(id)?.get(cache_key).map(|e| e.data.clone()),
            "tv" => cache.tv.get(id)?.get(cache_key).map(|e| e.data.clone()),
            _ => None,
        }
    }

    /// Updates memory at once; the file follows shortly after (see `flush`).
    pub fn set_cached_data(&self, key: &str, mut data: Value) -> Result<()> {
        let (media_type, id, cache_key) = split_tmdb_key(key)?;
        if media_type == "tv" && cache_key.starts_with("season_") {
            trim_season(&mut data);
        }
        {
            let mut cache = self.shared.access.lock().unwrap();
            let section = match media_type {
                "movie" => &mut cache.movies,
                "tv" => &mut cache.tv,
                _ => return Err(anyhow!("invalid media type: {media_type}")),
            };
            section
                .entry(id.to_string())
                .or_default()
                .insert(cache_key.to_string(), CacheEntry { data });
        }
        // The first change since the last write schedules the next one.
        if !self.shared.dirty.swap(true, Ordering::SeqCst) {
            let shared = self.shared.clone();
            std::thread::spawn(move || {
                std::thread::sleep(WRITE_DELAY);
                if let Err(e) = shared.write_if_dirty() {
                    tracing::warn!("could not save the TMDB cache: {e:#}");
                }
            });
        }
        Ok(())
    }

    /// Write any pending changes now. Call before the app exits.
    pub fn flush(&self) -> Result<()> {
        self.shared.write_if_dirty()
    }

    pub fn series_snapshot(&self, id: i32) -> TMDBCache {
        let mut snapshot = TMDBCache::default();
        let key = id.to_string();
        if let Some(series) = self.shared.access.lock().unwrap().tv.get(&key) {
            snapshot.tv.insert(key, series.clone());
        }
        snapshot
    }

    /// Reads the cache in place. `read` must not call back into this store.
    pub fn with_cache<R>(&self, read: impl FnOnce(&TMDBCache) -> R) -> R {
        read(&self.shared.access.lock().unwrap())
    }

    pub fn get_cache_snapshot(&self) -> Result<TMDBCache> {
        Ok(self.shared.access.lock().unwrap().clone())
    }

    pub fn clear_cache(&self) -> Result<()> {
        self.remove_now(|cache| *cache = TMDBCache::default())
    }

    #[allow(dead_code)]
    pub fn clear_movie_cache(&self, movie_id: i32) -> Result<()> {
        self.remove_now(|cache| {
            cache.movies.remove(&movie_id.to_string());
        })
    }

    #[allow(dead_code)]
    pub fn clear_tv_cache(&self, series_id: i32) -> Result<()> {
        self.remove_now(|cache| {
            cache.tv.remove(&series_id.to_string());
        })
    }

    /// Removals are written before returning, so the user sees any failure.
    fn remove_now(&self, remove: impl FnOnce(&mut TMDBCache)) -> Result<()> {
        let _writing = self.shared.writing.lock().unwrap();
        remove(&mut self.shared.access.lock().unwrap());
        self.shared.dirty.store(false, Ordering::SeqCst);
        self.shared.write()
    }
}

/// Drop the parts of a season response the app never shows. TMDB sends every episode's whole
/// cast and crew, which was most of the cache file. Returns true if anything was removed.
fn trim_season(season: &mut Value) -> bool {
    let Some(episodes) = season.get_mut("episodes").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for episode in episodes {
        for (field, is_crew) in [("guest_stars", false), ("crew", true)] {
            let Some(people) = episode.get_mut(field).and_then(Value::as_array_mut) else {
                continue;
            };
            let before = people.len();
            if is_crew {
                // Rows skip crew without a name and job, so those must not use up a place.
                people.retain(|person| {
                    ["name", "job"].iter().all(|key| {
                        person[*key]
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty())
                    })
                });
            }
            people.truncate(EPISODE_PEOPLE);
            changed |= people.len() != before;
            for person in people.iter_mut().filter_map(Value::as_object_mut) {
                let fields = person.len();
                person.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "id" | "name" | "character" | "job" | "department" | "profile_path"
                    )
                });
                changed |= person.len() != fields;
            }
        }
    }
    changed
}

fn split_tmdb_key(key: &str) -> Result<(&str, &str, &str)> {
    let mut parts = key.splitn(3, '_');
    let media_type = parts
        .next()
        .ok_or_else(|| anyhow!("invalid cache key format: {key}"))?;
    let id = parts
        .next()
        .ok_or_else(|| anyhow!("invalid cache key format: {key}"))?;
    let cache_key = parts
        .next()
        .ok_or_else(|| anyhow!("invalid cache key format: {key}"))?;
    Ok((media_type, id, cache_key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splits_movie_and_tv_cache() {
        let dir = tempfile_path("tmdb_store_split");
        let store = TMDBStore::open(dir.join("tmdb.json")).unwrap();

        store
            .set_cached_data("movie_10_details_en-US", json!({"id": 10}))
            .unwrap();
        store
            .set_cached_data("tv_20_season_1_en-US", json!({"id": 30}))
            .unwrap();

        assert_eq!(
            store.get_cached_data("movie_10_details_en-US").unwrap()["id"],
            10
        );
        assert_eq!(
            store.get_cached_data("tv_20_season_1_en-US").unwrap()["id"],
            30
        );

        let snap = store.get_cache_snapshot().unwrap();
        assert!(snap.movies["10"].contains_key("details_en-US"));
        assert!(snap.tv["20"].contains_key("season_1_en-US"));
    }

    #[test]
    fn changes_reach_the_file_once_flushed() {
        let path = tempfile_path("tmdb_store_flush").join("tmdb.json");
        let store = TMDBStore::open(path.clone()).unwrap();
        for id in 0..50 {
            store
                .set_cached_data(&format!("movie_{id}_details_en-US"), json!({"id": id}))
                .unwrap();
        }
        store.flush().unwrap();
        assert_eq!(
            TMDBStore::open(path.clone())
                .unwrap()
                .get_cache_snapshot()
                .unwrap()
                .movies
                .len(),
            50
        );

        store.clear_cache().unwrap();
        assert!(TMDBStore::open(path)
            .unwrap()
            .get_cache_snapshot()
            .unwrap()
            .movies
            .is_empty());
    }

    #[test]
    fn seasons_keep_only_the_people_an_episode_row_shows() {
        let person = |n: i32, job: &str| json!({"id": n, "name": format!("P{n}"), "job": job, "biography": "x"});
        let season = json!({"episodes": [{
            "id": 1,
            "guest_stars": (0..9).map(|n| person(n, "")).collect::<Vec<_>>(),
            "crew": [person(0, ""), person(1, "Director"), person(2, "Writer"),
                     person(3, "Editor"), person(4, "Camera"), person(5, "Gaffer")],
        }]});
        let path = tempfile_path("tmdb_store_trim").join("tmdb.json");
        // A file written by an earlier version is trimmed when it is opened.
        let old = json!({"tv": {"20": {"season_1_en-US": {"data": season}}}});
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let store = TMDBStore::open(path).unwrap();

        let episode = store.get_cached_data("tv_20_season_1_en-US").unwrap()["episodes"][0].clone();
        assert_eq!(
            episode["guest_stars"].as_array().unwrap().len(),
            EPISODE_PEOPLE
        );
        let crew = episode["crew"].as_array().unwrap();
        assert_eq!(crew.len(), EPISODE_PEOPLE);
        assert_eq!(crew[0]["job"], "Director");
        assert!(crew[0].get("biography").is_none());
    }

    fn tempfile_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("putmpv_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}
