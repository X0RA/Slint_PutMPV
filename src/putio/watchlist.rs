//! Account-wide watchlist. Tombstones prevent another device resurrecting removals.
use super::{
    client::ApiError,
    files::list_folder,
    folders::{
        delete_files, delete_trash_files, download_file_limited, find_or_create_folder,
        rename_file, upload_file,
    },
    PutioClient,
};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_WATCHLIST_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_WATCHLIST_TOTAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Movie,
    Tv,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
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

pub struct SyncOutput {
    pub all_entries: Vec<Entry>,
    pub folder_id: Option<u64>,
}

pub fn is_unauthorized(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ApiError>(),
            Some(ApiError::Unauthorized)
        )
    })
}

fn is_watchlist(name: &str) -> bool {
    name == "watchlist.json"
        || name
            .strip_prefix("watchlist")
            .and_then(|s| s.strip_suffix(".json"))
            .is_some_and(|s| s.starts_with('-') || s.starts_with('.') || s.starts_with(" ("))
}

pub fn merge_entry(entries: &mut BTreeMap<String, Entry>, entry: Entry) {
    let key = entry.key();
    if entries
        .get(&key)
        .is_none_or(|old| (entry.updated_ms, entry.deleted) > (old.updated_ms, old.deleted))
    {
        entries.insert(key, entry);
    }
}

pub fn visible_entries(entries: impl IntoIterator<Item = Entry>) -> Vec<Entry> {
    let mut visible: Vec<_> = entries.into_iter().filter(|e| !e.deleted).collect();
    visible.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.title.cmp(&b.title)));
    visible
}

async fn resolve_watchlist_folder(
    client: &PutioClient,
    token: &str,
    cached_folder_id: Option<u64>,
    create_if_missing: bool,
) -> Result<Option<(u64, Vec<super::types::PutIoFile>)>> {
    if let Some(folder_id) = cached_folder_id {
        match list_folder(client, token, folder_id).await {
            Ok(listing) => {
                let files = listing
                    .files
                    .into_iter()
                    .filter(|f| f.file_type != "FOLDER" && is_watchlist(&f.name))
                    .collect();
                return Ok(Some((folder_id, files)));
            }
            Err(ApiError::Unauthorized) => return Err(ApiError::Unauthorized.into()),
            Err(_) => {}
        }
    }
    let folder = list_folder(client, token, 0)
        .await?
        .files
        .into_iter()
        .filter(|f| f.file_type == "FOLDER" && f.name == "PutMPV")
        .max_by_key(|f| f.updated_at.clone());
    let folder_id = match folder {
        Some(f) => f.id,
        None if !create_if_missing => return Ok(None),
        None => find_or_create_folder(client, token, "PutMPV", 0).await?,
    };
    let files = list_folder(client, token, folder_id)
        .await?
        .files
        .into_iter()
        .filter(|f| f.file_type != "FOLDER" && is_watchlist(&f.name))
        .collect();
    Ok(Some((folder_id, files)))
}

pub async fn sync_with_local(
    client: &PutioClient,
    token: &str,
    local_entries: &[Entry],
    push_local: bool,
    cached_folder_id: Option<u64>,
    can_upload: impl Fn() -> bool,
) -> Result<SyncOutput> {
    ensure!(
        !token.is_empty(),
        "Sign in to put.io to use your watchlist."
    );
    let has_local = !local_entries.is_empty();
    let Some((folder_id, files)) =
        resolve_watchlist_folder(client, token, cached_folder_id, push_local && has_local).await?
    else {
        return Ok(SyncOutput {
            all_entries: local_entries.to_vec(),
            folder_id: None,
        });
    };

    let mut remote_entries = BTreeMap::new();
    let mut total_bytes: usize = 0;
    for file in &files {
        let remaining = MAX_WATCHLIST_TOTAL_BYTES.saturating_sub(total_bytes);
        ensure!(
            remaining > 0,
            "Remote watchlist snapshots exceed the size limit."
        );
        let cap = remaining.min(MAX_WATCHLIST_FILE_BYTES);
        if file.size > cap as u64 {
            return Err(ApiError::TooLarge.into());
        }
        let bytes = download_file_limited(client, token, file.id, cap).await?;
        total_bytes = total_bytes.saturating_add(bytes.len());
        let doc: Document = serde_json::from_slice(&bytes)?;
        ensure!(
            doc.version == 1,
            "Unsupported watchlist version. Update PutMPV before editing this list."
        );
        for entry in doc.entries {
            merge_entry(&mut remote_entries, entry);
        }
    }

    let mut merged = remote_entries.clone();
    for entry in local_entries {
        merge_entry(&mut merged, entry.clone());
    }

    let remote_needs_update = merged != remote_entries
        || (push_local && files.is_empty() && !merged.is_empty())
        || files.len() > 1;
    if remote_needs_update {
        ensure!(can_upload(), "Watchlist sync superseded before upload.");
        let doc = Document {
            version: 1,
            entries: merged.values().cloned().collect(),
        };
        let body = serialize_bounded_document(&doc)?;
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

    Ok(SyncOutput {
        all_entries: merged.into_values().collect(),
        folder_id: Some(folder_id),
    })
}

fn serialize_bounded_document(doc: &Document) -> Result<Vec<u8>> {
    let pretty = serde_json::to_vec_pretty(doc)?;
    if pretty.len() <= MAX_WATCHLIST_FILE_BYTES {
        return Ok(pretty);
    }
    let compact = serde_json::to_vec(doc)?;
    ensure!(
        compact.len() <= MAX_WATCHLIST_FILE_BYTES,
        "Watchlist exceeds the 2 MiB remote snapshot size limit."
    );
    Ok(compact)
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
        merge_entry(&mut entries, entry(MediaKind::Tv, 2, true));
        merge_entry(&mut entries, entry(MediaKind::Tv, 1, false));
        merge_entry(&mut entries, entry(MediaKind::Movie, 1, false));
        assert!(entries["tv:42"].deleted);
        assert!(!entries["movie:42"].deleted);
        merge_entry(&mut entries, entry(MediaKind::Tv, 3, false));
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

    #[test]
    fn bounded_serializer_rejects_oversized_watchlist_snapshot() {
        let huge = Entry {
            tmdb_id: 1,
            kind: MediaKind::Movie,
            title: "x".repeat(MAX_WATCHLIST_FILE_BYTES + 1024),
            year: "2026".into(),
            updated_ms: 1,
            deleted: false,
        };
        let doc = Document {
            version: 1,
            entries: vec![huge],
        };
        assert!(serialize_bounded_document(&doc).is_err());
    }
}
