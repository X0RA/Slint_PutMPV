use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{config_dir, write_atomic};
use crate::putio::watchlist::{merge_entry, visible_entries, Entry};

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalWatchlistFile {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_hash: Option<String>,
    #[serde(default)]
    entries: Vec<Entry>,
    #[serde(default)]
    dirty: bool,
}

#[derive(Debug, Clone)]
pub struct WatchlistStore {
    path: PathBuf,
    /// Watch Sync profile slug. Empty for the list kept only on this device.
    profile: String,
    account_hash: Option<String>,
    entries: BTreeMap<String, Entry>,
    dirty: bool,
}

pub fn account_hash_for_token(token: &str) -> Option<String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    Some(
        digest[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
}

impl WatchlistStore {
    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("watchlist.json");
        Self::load_from(path)
    }

    pub fn load_from(path: PathBuf) -> Result<Self> {
        let (account_hash, entries, dirty) = match std::fs::read(&path) {
            Ok(bytes) if bytes.is_empty() => (None, BTreeMap::new(), false),
            Ok(bytes) => match serde_json::from_slice::<LocalWatchlistFile>(&bytes) {
                Ok(file) if file.version == STORE_VERSION => {
                    let mut map = BTreeMap::new();
                    for entry in file.entries {
                        merge_entry(&mut map, entry);
                    }
                    (file.account_hash, map, file.dirty)
                }
                _ => (None, BTreeMap::new(), false),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, BTreeMap::new(), false),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path,
            profile: String::new(),
            account_hash,
            entries,
            dirty,
        })
    }

    fn file_name(profile: &str) -> String {
        if profile.is_empty() {
            "watchlist.json".into()
        } else {
            format!("watchlist-{profile}.json")
        }
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// The list of another profile, stored beside this one.
    pub fn for_profile(&self, profile: &str) -> Result<Self> {
        let mut store = Self::load_from(self.path.with_file_name(Self::file_name(profile)))?;
        store.profile = profile.to_string();
        Ok(store)
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn all_entries(&self) -> Vec<Entry> {
        self.entries.values().cloned().collect()
    }

    pub fn visible(&self) -> Vec<Entry> {
        visible_entries(self.entries.values().cloned())
    }

    /// Ensure cached entries belong to `token`. If the persisted cache belongs to
    /// a different account (or `token` is empty), wipes local entries atomically.
    /// Returns `true` if the cache was reset for a new/different account.
    pub fn ensure_account(&mut self, token: &str) -> Result<bool> {
        let expected = account_hash_for_token(token);
        if expected.is_none() {
            if self.entries.is_empty() && !self.dirty && self.account_hash.is_none() {
                return Ok(false);
            }
            self.clear()?;
            return Ok(true);
        }
        if self.account_hash == expected {
            return Ok(false);
        }
        // Only adopt an un-tagged cache if it is completely empty and clean; a
        // non-empty or dirty un-tagged cache has unknown ownership and could
        // otherwise upload or apply pending removals to the wrong account.
        let reset = self.account_hash.is_some() || !self.entries.is_empty() || self.dirty;
        let next_entries = if reset {
            BTreeMap::new()
        } else {
            self.entries.clone()
        };
        let next_dirty = if reset { false } else { self.dirty };
        self.write_snapshot(&expected, &next_entries, next_dirty)?;
        self.account_hash = expected;
        self.entries = next_entries;
        self.dirty = next_dirty;
        Ok(reset)
    }

    pub fn apply_local_change(&mut self, mut entry: Entry, token: &str) -> Result<Vec<Entry>> {
        let expected = account_hash_for_token(token);
        let mismatch = self.account_hash != expected
            && (self.account_hash.is_some() || !self.entries.is_empty() || self.dirty);
        let mut next_entries = if mismatch {
            BTreeMap::new()
        } else {
            self.entries.clone()
        };
        let now = now_ms();
        let key = entry.key();
        entry.updated_ms = now.max(
            next_entries
                .get(&key)
                .map_or(0, |old| old.updated_ms.saturating_add(1)),
        );
        next_entries.insert(key, entry);
        let next_hash = expected.or_else(|| self.account_hash.clone());
        self.write_snapshot(&next_hash, &next_entries, true)?;
        self.account_hash = next_hash;
        self.entries = next_entries;
        self.dirty = true;
        Ok(self.visible())
    }

    pub fn merge_remote(
        &mut self,
        remote: Vec<Entry>,
        clear_dirty: bool,
        token: &str,
    ) -> Result<(Vec<Entry>, bool)> {
        let next_hash = account_hash_for_token(token).or_else(|| self.account_hash.clone());
        let mut next_entries = self.entries.clone();
        for entry in remote {
            merge_entry(&mut next_entries, entry);
        }
        let next_dirty = if clear_dirty { false } else { self.dirty };
        let entries_changed = next_entries != self.entries;
        let dirty_changed = next_dirty != self.dirty;
        let hash_changed = next_hash != self.account_hash;
        if entries_changed || dirty_changed || hash_changed {
            self.write_snapshot(&next_hash, &next_entries, next_dirty)?;
            self.account_hash = next_hash;
            self.entries = next_entries;
            self.dirty = next_dirty;
        }
        Ok((self.visible(), entries_changed))
    }

    pub fn clear(&mut self) -> Result<()> {
        let empty = BTreeMap::new();
        self.write_snapshot(&None, &empty, false)?;
        self.account_hash = None;
        self.entries = empty;
        self.dirty = false;
        Ok(())
    }

    /// Forgets every profile's list on this device.
    pub fn clear_all(&mut self) -> Result<()> {
        self.clear()?;
        let Some(dir) = self.path.parent() else {
            return Ok(());
        };
        for file in std::fs::read_dir(dir)? {
            let path = file?.path();
            let is_other_list = path != self.path
                && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n == Self::file_name("")
                        || (n.starts_with("watchlist-") && n.ends_with(".json"))
                });
            if is_other_list {
                std::fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    fn write_snapshot(
        &self,
        account_hash: &Option<String>,
        entries: &BTreeMap<String, Entry>,
        dirty: bool,
    ) -> Result<()> {
        write_atomic(
            &self.path,
            &LocalWatchlistFile {
                version: STORE_VERSION,
                account_hash: account_hash.clone(),
                entries: entries.values().cloned().collect(),
                dirty,
            },
        )
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::putio::watchlist::MediaKind;

    fn entry(tmdb_id: i32, kind: MediaKind, title: &str, updated_ms: u64, deleted: bool) -> Entry {
        Entry {
            tmdb_id,
            kind,
            title: title.into(),
            year: "2024".into(),
            updated_ms,
            deleted,
        }
    }

    #[test]
    fn persists_optimistic_changes_and_merges_remote_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchlist.json");
        let mut store = WatchlistStore::load_from(path.clone()).unwrap();
        assert!(!store.is_dirty());

        let visible = store
            .apply_local_change(entry(10, MediaKind::Movie, "Arrival", 0, false), "tok-a")
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert!(store.is_dirty());

        let reloaded = WatchlistStore::load_from(path.clone()).unwrap();
        assert!(reloaded.is_dirty());
        assert_eq!(reloaded.visible().len(), 1);
        assert_eq!(reloaded.visible()[0].title, "Arrival");

        let added_ms = reloaded.visible()[0].updated_ms;
        let (merged, changed) = store
            .merge_remote(
                vec![
                    entry(10, MediaKind::Movie, "Arrival", added_ms + 5, true),
                    entry(20, MediaKind::Tv, "Dark", added_ms + 1, false),
                ],
                true,
                "tok-a",
            )
            .unwrap();
        assert!(changed);
        assert!(!store.is_dirty());
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].tmdb_id, 20);
    }

    #[test]
    fn rapid_re_add_after_remove_bumps_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchlist.json");
        let mut store = WatchlistStore::load_from(path).unwrap();
        store
            .apply_local_change(entry(1, MediaKind::Movie, "Dune", 0, false), "tok-a")
            .unwrap();
        store
            .apply_local_change(entry(1, MediaKind::Movie, "Dune", 0, true), "tok-a")
            .unwrap();
        assert!(store.visible().is_empty());
        let visible = store
            .apply_local_change(entry(1, MediaKind::Movie, "Dune", 0, false), "tok-a")
            .unwrap();
        assert_eq!(visible.len(), 1);
    }

    #[test]
    fn switching_accounts_wipes_previous_account_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchlist.json");
        let mut store = WatchlistStore::load_from(path.clone()).unwrap();
        store
            .apply_local_change(entry(1, MediaKind::Movie, "Dune", 0, false), "tok-a")
            .unwrap();
        assert_eq!(store.visible().len(), 1);

        let reset = store.ensure_account("tok-b").unwrap();
        assert!(reset);
        assert!(store.visible().is_empty());
        assert!(!store.is_dirty());

        let reloaded = WatchlistStore::load_from(path).unwrap();
        assert!(reloaded.visible().is_empty());
    }

    #[test]
    fn failed_save_leaves_in_memory_state_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        // Directory path cannot be replaced by an atomic file write.
        let mut store = WatchlistStore::load_from(dir.path().join("watchlist.json")).unwrap();
        store
            .apply_local_change(entry(1, MediaKind::Movie, "Dune", 0, false), "tok-a")
            .unwrap();
        store.path = dir.path().to_path_buf();
        assert!(store
            .apply_local_change(entry(2, MediaKind::Movie, "Arrival", 0, false), "tok-a")
            .is_err());
        assert_eq!(store.visible().len(), 1);
        assert_eq!(store.visible()[0].tmdb_id, 1);
    }

    #[test]
    fn each_profile_keeps_its_own_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut local = WatchlistStore::load_from(dir.path().join("watchlist.json")).unwrap();
        local
            .apply_local_change(entry(1, MediaKind::Movie, "Dune", 0, false), "tok-a")
            .unwrap();
        let mut sam = local.for_profile("sam").unwrap();
        assert_eq!(sam.profile(), "sam");
        assert!(sam.visible().is_empty());
        sam.apply_local_change(entry(2, MediaKind::Movie, "Arrival", 0, false), "tok-a")
            .unwrap();
        assert_eq!(sam.for_profile("").unwrap().visible()[0].tmdb_id, 1);

        std::fs::write(dir.path().join("config.json"), b"{}").unwrap();
        sam.clear_all().unwrap();
        assert!(sam.visible().is_empty());
        assert!(!dir.path().join("watchlist.json").exists());
        assert!(dir.path().join("config.json").exists());
    }

    #[test]
    fn legacy_untagged_nonempty_cache_is_wiped_before_claiming_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watchlist.json");
        let legacy_json = serde_json::json!({
            "version": 1,
            "dirty": true,
            "entries": [entry(7, MediaKind::Movie, "Legacy Movie", 100, false)]
        });
        std::fs::write(&path, serde_json::to_vec(&legacy_json).unwrap()).unwrap();

        let mut store = WatchlistStore::load_from(path.clone()).unwrap();
        assert_eq!(store.all_entries().len(), 1);
        let reset = store.ensure_account("tok-new").unwrap();
        assert!(reset);
        assert!(store.all_entries().is_empty());
        assert!(!store.is_dirty());

        let reloaded = WatchlistStore::load_from(path).unwrap();
        assert!(reloaded.all_entries().is_empty());
        assert!(!reloaded.is_dirty());
    }
}
