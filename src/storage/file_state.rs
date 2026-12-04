use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, read_json_or_quarantine, write_atomic_compact};

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FileStateFile {
    #[serde(deserialize_with = "read_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hash: Option<String>,
    pub entries: BTreeMap<String, FileStateEntry>,
}

fn read_version<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let version = u32::deserialize(d)?;
    if version == STORE_VERSION {
        Ok(version)
    } else {
        Err(serde::de::Error::custom(format!(
            "unsupported watch state version {version}"
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchState {
    Unwatched,
    Partial,
    Watched,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq)]
pub struct FileStateEntry {
    #[serde(default)]
    pub position_secs: f64,
    #[serde(default)]
    pub duration_secs: f64,
    #[serde(default)]
    pub played: bool,
    #[serde(default)]
    pub updated_at: i64,
}

impl FileStateEntry {
    pub fn is_completed(&self) -> bool {
        self.played
            || (self.duration_secs > 0.0
                && (self.position_secs / self.duration_secs).clamp(0.0, 1.0) >= 0.9)
    }

    pub fn progress_ratio(&self) -> f32 {
        if self.played {
            1.0
        } else if self.duration_secs > 0.0 {
            (self.position_secs / self.duration_secs).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    pub fn watch_state(&self) -> WatchState {
        if self.is_completed() {
            WatchState::Watched
        } else if self.progress_ratio() >= 0.05 {
            WatchState::Partial
        } else {
            WatchState::Unwatched
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileStateStore {
    path: PathBuf,
    account_hash: Option<String>,
    entries: BTreeMap<String, FileStateEntry>,
}

impl FileStateStore {
    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("file_state.json");
        let file: FileStateFile = read_json_or_quarantine(&path)?;
        Ok(Self {
            path,
            account_hash: file.account_hash,
            entries: file.entries,
        })
    }

    pub fn switching_accounts(&self, token: &str) -> bool {
        self.account_hash.is_some() && !self.belongs_to(token)
    }

    pub fn belongs_to(&self, token: &str) -> bool {
        self.account_hash == super::watchlist_store::account_hash_for_token(token)
    }

    pub fn ensure_account(&mut self, token: &str) -> Result<bool> {
        let next_hash = super::watchlist_store::account_hash_for_token(token);
        if next_hash.is_none() {
            // Signing out: clear active watch history and untag the store.
            let reset = self.account_hash.is_some() || !self.entries.is_empty();
            if !reset {
                return Ok(false);
            }
            let next = Self {
                path: self.path.clone(),
                account_hash: None,
                entries: BTreeMap::new(),
            };
            next.save()?;
            *self = next;
            return Ok(true);
        }
        if self.account_hash == next_hash {
            return Ok(false);
        }
        if self.account_hash.is_none() {
            // Upgrading from a pre-account-tagged file_state.json: adopt the
            // existing local history for the signed-in account instead of wiping it.
            let next = Self {
                path: self.path.clone(),
                account_hash: next_hash,
                entries: self.entries.clone(),
            };
            next.save()?;
            *self = next;
            return Ok(false);
        }
        // Genuine switch to a different account: start with an empty store so
        // the previous account's watch history cannot leak into the new one.
        let next = Self {
            path: self.path.clone(),
            account_hash: next_hash,
            entries: BTreeMap::new(),
        };
        next.save()?;
        *self = next;
        Ok(true)
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn entries(&self) -> &BTreeMap<String, FileStateEntry> {
        &self.entries
    }

    pub fn set_watched(&mut self, id: u64, watched: bool) {
        let key = id.to_string();
        let mut entry = self.entries.get(&key).copied().unwrap_or_default();
        entry.played = watched;
        if !watched {
            entry.position_secs = 0.0;
        }
        entry.updated_at = now_unix();
        self.entries.insert(key, entry);
    }

    pub fn update_position(&mut self, id: u64, position_secs: f64, duration_secs: f64) {
        let key = id.to_string();
        let mut entry = self.entries.get(&key).copied().unwrap_or_default();
        entry.position_secs = finite_nonnegative(position_secs);
        if duration_secs.is_finite() && duration_secs > 0.0 {
            entry.duration_secs = duration_secs;
        }
        entry.updated_at = now_unix();
        self.entries.insert(key, entry);
    }

    pub fn clear_played(&mut self) -> bool {
        let mut changed = false;
        let updated_at = now_unix();
        for entry in self.entries.values_mut() {
            if entry.played || entry.position_secs > 0.0 || entry.duration_secs > 0.0 {
                entry.played = false;
                entry.position_secs = 0.0;
                entry.duration_secs = 0.0;
                entry.updated_at = updated_at;
                changed = true;
            }
        }
        changed
    }

    pub fn merge(&mut self, remote: &BTreeMap<String, FileStateEntry>) -> bool {
        merge_entries(&mut self.entries, remote)
    }

    #[allow(dead_code)]
    pub fn replace(&mut self, entries: BTreeMap<String, FileStateEntry>) {
        self.entries = entries;
    }

    pub fn account_hash(&self) -> Option<String> {
        self.account_hash.clone()
    }

    pub fn save_snapshot(
        path: &std::path::Path,
        account_hash: &Option<String>,
        entries: &BTreeMap<String, FileStateEntry>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Snapshot<'a> {
            version: u32,
            account_hash: &'a Option<String>,
            entries: &'a BTreeMap<String, FileStateEntry>,
        }
        write_atomic_compact(
            path,
            &Snapshot {
                version: STORE_VERSION,
                account_hash,
                entries,
            },
        )
    }

    pub fn save(&self) -> Result<()> {
        Self::save_snapshot(&self.path, &self.account_hash, &self.entries)
    }
}

pub fn merge_entries(
    local: &mut BTreeMap<String, FileStateEntry>,
    remote: &BTreeMap<String, FileStateEntry>,
) -> bool {
    let mut changed = false;
    for (id, entry) in remote {
        if local
            .get(id)
            .is_none_or(|current| entry.updated_at > current.updated_at)
        {
            local.insert(id.clone(), *entry);
            changed = true;
        }
    }
    changed
}

pub fn count_completed(entries: &BTreeMap<String, FileStateEntry>) -> usize {
    entries
        .values()
        .filter(|entry| matches!(entry.watch_state(), WatchState::Watched))
        .count()
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
    fn switching_accounts_excludes_old_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = FileStateStore {
            path: dir.path().join("state"),
            account_hash: None,
            entries: BTreeMap::new(),
        };
        store.ensure_account("A").unwrap();
        store.set_watched(1, true);
        let mut other = store.entries.clone();
        other.get_mut("1").unwrap().played = false;
        assert!(!store.merge(&other));
        assert!(store.entries["1"].played);
        assert!(store.ensure_account("B").unwrap());
        assert!(store.entries.is_empty());
        assert!(store.belongs_to("B"));
    }

    #[test]
    fn legacy_untagged_history_is_preserved_on_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = FileStateStore {
            path: dir.path().join("file_state.json"),
            account_hash: None,
            entries: BTreeMap::new(),
        };
        store.set_watched(42, true);
        assert!(!store.ensure_account("A").unwrap());
        assert!(store.belongs_to("A"));
        assert!(store.entries["42"].played);
    }
    #[test]
    fn merge_prefers_newer_entries() {
        let mut store = FileStateStore {
            path: PathBuf::from("unused"),
            account_hash: None,
            entries: BTreeMap::from([
                (
                    "1".to_string(),
                    FileStateEntry {
                        position_secs: 10.0,
                        duration_secs: 100.0,
                        played: true,
                        updated_at: 10,
                    },
                ),
                (
                    "2".to_string(),
                    FileStateEntry {
                        position_secs: 20.0,
                        duration_secs: 100.0,
                        played: true,
                        updated_at: 30,
                    },
                ),
            ]),
        };
        let remote = BTreeMap::from([
            (
                "1".to_string(),
                FileStateEntry {
                    position_secs: 40.0,
                    duration_secs: 100.0,
                    played: false,
                    updated_at: 20,
                },
            ),
            (
                "3".to_string(),
                FileStateEntry {
                    position_secs: 90.0,
                    duration_secs: 100.0,
                    played: true,
                    updated_at: 40,
                },
            ),
        ]);
        assert!(store.merge(&remote));
        assert!(!store.entries["1"].played);
        assert!(store.entries["2"].played);
        assert!(store.entries["3"].played);
    }

    #[test]
    fn clear_played_preserves_entries() {
        let mut store = FileStateStore {
            path: PathBuf::from("unused"),
            account_hash: None,
            entries: BTreeMap::from([
                (
                    "1".to_string(),
                    FileStateEntry {
                        position_secs: 10.0,
                        duration_secs: 100.0,
                        played: true,
                        updated_at: 10,
                    },
                ),
                (
                    "2".to_string(),
                    FileStateEntry {
                        position_secs: 20.0,
                        duration_secs: 100.0,
                        played: false,
                        updated_at: 30,
                    },
                ),
            ]),
        };
        assert!(store.clear_played());
        assert_eq!(store.entries.len(), 2);
        assert!(!store.entries.values().any(|entry| entry.played));
        assert!(!store
            .entries
            .values()
            .any(|entry| entry.position_secs > 0.0));
    }

    #[test]
    fn completion_and_progress_are_derived() {
        let unwatched = FileStateEntry::default();
        assert_eq!(unwatched.watch_state(), WatchState::Unwatched);
        assert_eq!(unwatched.progress_ratio(), 0.0);

        let partial = FileStateEntry {
            position_secs: 89.0,
            duration_secs: 100.0,
            played: false,
            updated_at: 1,
        };
        assert!(!partial.is_completed());
        assert_eq!(partial.watch_state(), WatchState::Partial);

        let completed = FileStateEntry {
            position_secs: 90.0,
            duration_secs: 100.0,
            played: false,
            updated_at: 1,
        };
        assert!(completed.is_completed());
        assert_eq!(completed.watch_state(), WatchState::Watched);

        let explicit = FileStateEntry {
            played: true,
            ..Default::default()
        };
        assert_eq!(explicit.progress_ratio(), 1.0);
        assert!(explicit.is_completed());
    }
}
