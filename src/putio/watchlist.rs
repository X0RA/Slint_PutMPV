//! Account-wide watchlist. Tombstones prevent another device resurrecting removals.
use super::{
    files::list_folder,
    folders::{
        delete_files, delete_trash_files, download_file, find_or_create_folder, rename_file,
        upload_file,
    },
    PutioClient,
};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Movie,
    Tv,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub tmdb_id: i32,
    pub kind: MediaKind,
    pub title: String,
    pub year: String,
    pub updated_ms: u64,
    pub deleted: bool,
}
impl Entry {
    pub fn key(&self) -> String {
        format!(
            "{}:{}",
            if self.kind == MediaKind::Movie {
                "movie"
            } else {
                "tv"
            },
            self.tmdb_id
        )
    }
}
#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    entries: Vec<Entry>,
}

fn is_watchlist(name: &str) -> bool {
    name == "watchlist.json"
        || name
            .strip_prefix("watchlist")
            .and_then(|s| s.strip_suffix(".json"))
            .is_some_and(|s| s.starts_with('-') || s.starts_with('.') || s.starts_with(" ("))
}
fn merge(entries: &mut BTreeMap<String, Entry>, entry: Entry) {
    let key = entry.key();
    if entries
        .get(&key)
        .is_none_or(|old| (entry.updated_ms, entry.deleted) > (old.updated_ms, old.deleted))
    {
        entries.insert(key, entry);
    }
}

pub async fn sync(client: &PutioClient, token: &str, change: Option<Entry>) -> Result<Vec<Entry>> {
    ensure!(
        !token.is_empty(),
        "Sign in to put.io to use your watchlist."
    );
    let folder = list_folder(client, token, 0)
        .await?
        .files
        .into_iter()
        .filter(|f| f.file_type == "FOLDER" && f.name == "PutMPV")
        .max_by_key(|f| f.updated_at.clone());
    let folder_id = match folder {
        Some(f) => f.id,
        None if change.is_none() => return Ok(vec![]),
        None => find_or_create_folder(client, token, "PutMPV", 0).await?,
    };
    let files: Vec<_> = list_folder(client, token, folder_id)
        .await?
        .files
        .into_iter()
        .filter(|f| f.file_type != "FOLDER" && is_watchlist(&f.name))
        .collect();
    let mut entries = BTreeMap::new();
    for file in &files {
        let doc: Document = serde_json::from_slice(&download_file(client, token, file.id).await?)?;
        ensure!(
            doc.version == 1,
            "Unsupported watchlist version. Update PutMPV before editing this list."
        );
        for entry in doc.entries {
            merge(&mut entries, entry);
        }
    }
    if let Some(mut entry) = change {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as u64;
        entry.updated_ms = now.max(
            entries
                .get(&entry.key())
                .map_or(0, |old| old.updated_ms.saturating_add(1)),
        );
        entries.insert(entry.key(), entry);
        let body = serde_json::to_vec_pretty(&Document {
            version: 1,
            entries: entries.values().cloned().collect(),
        })?;
        let uploaded = upload_file(client, token, folder_id, "watchlist.json", body).await?;
        // Only retire snapshots we actually read. Concurrent uploads remain mergeable.
        let old: Vec<_> = files
            .iter()
            .map(|f| f.id)
            .filter(|id| *id != uploaded.id)
            .collect();
        if !old.is_empty() {
            match delete_files(client, token, &old).await {
                Ok(()) => {
                    // Purge only the snapshots retired by this successful upload.
                    if let Err(e) = delete_trash_files(client, token, &old).await {
                        tracing::warn!(
                            "could not purge watchlist snapshots from put.io trash: {e}"
                        );
                    }
                }
                Err(e) => tracing::warn!("watchlist snapshot cleanup failed: {e}"),
            }
        }
        if uploaded.name != "watchlist.json" {
            if let Err(e) = rename_file(client, token, uploaded.id, "watchlist.json").await {
                tracing::warn!("watchlist rename failed: {e}");
            }
        }
    }
    let mut visible: Vec<_> = entries.into_values().filter(|e| !e.deleted).collect();
    visible.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.title.cmp(&b.title)));
    Ok(visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(kind: MediaKind, time: u64, deleted: bool) -> Entry {
        Entry {
            tmdb_id: 42,
            kind,
            title: "Example".into(),
            year: "2026".into(),
            updated_ms: time,
            deleted,
        }
    }
    #[test]
    fn merges_removals_and_keeps_movie_and_tv_ids_separate() {
        let mut entries = BTreeMap::new();
        merge(&mut entries, entry(MediaKind::Tv, 2, true));
        merge(&mut entries, entry(MediaKind::Tv, 1, false));
        merge(&mut entries, entry(MediaKind::Movie, 1, false));
        assert!(entries["tv:42"].deleted);
        assert!(!entries["movie:42"].deleted);
        merge(&mut entries, entry(MediaKind::Tv, 3, false));
        assert!(!entries["tv:42"].deleted);
    }
    #[test]
    fn recognizes_only_watchlist_snapshots() {
        for name in [
            "watchlist.json",
            "watchlist-abc.json",
            "watchlist.xyz.json",
            "watchlist (1).json",
        ] {
            assert!(is_watchlist(name));
        }
        for name in [
            "watchlist_backup.json",
            "profile_file_state.json",
            "watchlist.txt",
        ] {
            assert!(!is_watchlist(name));
        }
    }
}
