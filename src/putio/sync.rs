use std::collections::BTreeMap;

use crate::storage::config::ConfigStore;
use crate::storage::file_state::{count_completed, merge_entries, FileStateEntry, FileStateFile};
use anyhow::{anyhow, Result};
use tracing::warn;

use super::client::PutioClient;
use super::files::list_folder;
use super::folders::{
    delete_files, delete_trash_files, download_file, find_or_create_folder, rename_file,
    upload_file,
};
use super::types::PutIoFile;

const REMOTE_FOLDER: &str = "PutMPV";
const PROFILE_SUFFIX: &str = "_file_state.json";

#[derive(Debug, Clone)]
pub struct SyncProfile {
    pub slug: String,
    pub name: String,
    pub total_played: usize,
}

pub async fn list_profiles(
    client: &PutioClient,
    token: &str,
    cfg: &ConfigStore,
) -> Result<Vec<SyncProfile>> {
    let root = list_folder(client, token, 0).await?;
    let Some(folder) = root
        .files
        .iter()
        .filter(|file| file.file_type == "FOLDER" && file.name == REMOTE_FOLDER)
        .max_by_key(|file| file.updated_at.clone())
    else {
        return Ok(Vec::new());
    };
    let files = list_folder(client, token, folder.id).await?.files;
    let mut profiles = Vec::new();
    for (slug, ids) in profile_snapshots(files) {
        let (state, incorporated) =
            collect_snapshots_best_effort(ids, |id| download_state(client, token, id)).await;
        if incorporated.is_empty() {
            warn!("skipping unreadable remote sync profile '{slug}' in profile list");
            continue;
        }
        profiles.push(SyncProfile {
            name: profile_name_from_slug(cfg, &slug),
            slug,
            total_played: count_completed(&state),
        });
    }
    profiles.sort_by(|a, b| a.name.cmp(&b.name).then(a.slug.cmp(&b.slug)));
    Ok(profiles)
}

pub fn disable_sync(cfg: &ConfigStore) -> Result<()> {
    cfg.clear_file_state_sync_profile()
}

pub async fn sync_profile(
    client: &PutioClient,
    token: &str,
    mut entries: BTreeMap<String, FileStateEntry>,
    slug: &str,
    create_empty: bool,
) -> Result<BTreeMap<String, FileStateEntry>> {
    let folder_id = find_or_create_folder(client, token, REMOTE_FOLDER, 0).await?;
    let files = list_folder(client, token, folder_id).await?.files;
    let ids = profile_snapshots(files).remove(slug).unwrap_or_default();
    let (remote, incorporated) =
        collect_snapshots(ids, |id| download_state(client, token, id)).await?;
    merge_entries(&mut entries, &remote);
    if entries == remote && incorporated.len() <= 1 && !(create_empty && incorporated.is_empty()) {
        return Ok(entries);
    }
    let canonical = profile_filename(slug);
    let body = serde_json::to_vec(&FileStateFile {
        version: 1,
        account_hash: None,
        entries: entries.clone(),
    })?;
    let uploaded = upload_file(client, token, folder_id, &canonical, body).await?;
    let trashed: Vec<_> = incorporated
        .into_iter()
        .filter(|id| *id != uploaded.id)
        .collect();
    if !trashed.is_empty() {
        delete_files(client, token, &trashed).await?;
    }
    if uploaded.name != canonical {
        if let Err(e) = rename_file(client, token, uploaded.id, &canonical).await {
            // Cosmetic; the file is uploaded and indexable by slug regardless.
            warn!("could not rename uploaded profile to canonical name: {e}");
        }
    }
    if !trashed.is_empty() {
        if let Err(e) = delete_trash_files(client, token, &trashed).await {
            // The replacement snapshot is already uploaded and old files trashed.
            warn!("could not purge superseded profile files from put.io trash: {e}");
        }
    }
    Ok(entries)
}

async fn download_state(
    client: &PutioClient,
    token: &str,
    file_id: u64,
) -> Result<BTreeMap<String, FileStateEntry>> {
    let bytes = download_file(client, token, file_id).await?;
    decode_state(&bytes)
}

fn decode_state(bytes: &[u8]) -> Result<BTreeMap<String, FileStateEntry>> {
    let file: FileStateFile = serde_json::from_slice(bytes)?;
    Ok(file.entries)
}

type Entries = BTreeMap<String, FileStateEntry>;

async fn collect_snapshots_best_effort<F: std::future::Future<Output = Result<Entries>>>(
    ids: Vec<u64>,
    mut download: impl FnMut(u64) -> F,
) -> (Entries, Vec<u64>) {
    let mut merged = BTreeMap::new();
    let mut incorporated = Vec::new();
    for id in ids {
        match download(id).await {
            Ok(state) => {
                merge_entries(&mut merged, &state);
                incorporated.push(id);
            }
            Err(err) => {
                warn!("skipping undecodable remote sync snapshot {id}: {err}");
            }
        }
    }
    (merged, incorporated)
}

async fn collect_snapshots<F: std::future::Future<Output = Result<Entries>>>(
    ids: Vec<u64>,
    mut download: impl FnMut(u64) -> F,
) -> Result<(Entries, Vec<u64>)> {
    if ids.is_empty() {
        return Ok((BTreeMap::new(), Vec::new()));
    }
    let mut merged = BTreeMap::new();
    let mut incorporated = Vec::new();
    let mut last_err = None;
    for id in ids {
        match download(id).await {
            Ok(state) => {
                merge_entries(&mut merged, &state);
                incorporated.push(id);
            }
            Err(err) => {
                // Never include an undecodable or newer-version file in the purge list.
                warn!("skipping undecodable remote sync snapshot {id}: {err}");
                last_err = Some(err);
            }
        }
    }
    if incorporated.is_empty() {
        return Err(last_err.unwrap_or_else(|| anyhow!("no remote profile snapshots decoded")));
    }
    Ok((merged, incorporated))
}

fn profile_snapshots(mut files: Vec<PutIoFile>) -> BTreeMap<String, Vec<u64>> {
    files.sort_by_key(|file| std::cmp::Reverse((file.updated_at.clone(), file.id)));
    let mut profiles: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for file in files {
        if file.file_type != "FOLDER" {
            if let Some(slug) = parse_profile_slug(&file.name) {
                profiles.entry(slug).or_default().push(file.id);
            }
        }
    }
    profiles
}

pub fn slugify(name: &str) -> Result<String> {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in name.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        Err(anyhow!(
            "profile name must include at least one ASCII letter or number"
        ))
    } else {
        Ok(slug)
    }
}

fn profile_filename(slug: &str) -> String {
    format!("{slug}{PROFILE_SUFFIX}")
}

fn parse_profile_slug(filename: &str) -> Option<String> {
    let name = filename.strip_suffix(".json")?;
    let marker = "_file_state";
    let marker_index = name.find(marker)?;
    let suffix = &name[marker_index + marker.len()..];
    if let Some(first) = suffix.chars().next() {
        if first.is_ascii_alphanumeric() || first == '_' {
            return None;
        }
    }
    let slug = &name[..marker_index];
    (!slug.is_empty()).then(|| slug.to_string())
}

fn profile_name_from_slug(cfg: &ConfigStore, slug: &str) -> String {
    let (configured_slug, configured_name) = cfg.file_state_sync_profile();
    if configured_slug == slug && !configured_name.trim().is_empty() {
        configured_name
    } else {
        slug.replace('-', " ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn undecodable_snapshots_are_never_purged_and_block_empty_overwrite() {
        let download = |id| async move {
            match id {
                1 => decode_state(br#"{"version":1,"entries":{"a":{"updated_at":1},"b":{}}}"#),
                2 => decode_state(br#"{"version":1,"entries":{"a":{"updated_at":2},"c":{}}}"#),
                3 => decode_state(b"broken"),
                _ => decode_state(br#"{"version":2,"entries":{}}"#),
            }
        };
        let (merged, purge_candidates) = collect_snapshots(vec![1, 2], download).await.unwrap();
        assert_eq!(merged.len(), 3);
        assert_eq!(merged["a"].updated_at, 2);
        assert_eq!(purge_candidates, [1, 2]);
        // Healthy snapshot alongside a stray corrupt/newer file: healthy one is merged,
        // undecodable one is excluded from purge_candidates.
        for bad in [3, 4] {
            let (partial, purgable) = collect_snapshots(vec![1, bad], download).await.unwrap();
            assert_eq!(partial.len(), 2);
            assert_eq!(purgable, [1]);
            // If every snapshot for the profile is undecodable, fail instead of overwriting.
            assert!(collect_snapshots(vec![bad], download).await.is_err());
        }
    }

    #[test]
    fn slugifies_profile_names() {
        assert_eq!(slugify("Test Profile").unwrap(), "test-profile");
        assert_eq!(slugify(" a__b  c ").unwrap(), "a-b-c");
        assert!(slugify("東京").is_err());
    }

    #[test]
    fn parses_putio_renamed_profile_files() {
        assert_eq!(
            parse_profile_slug("xora_file_state.json").as_deref(),
            Some("xora")
        );
        assert_eq!(
            parse_profile_slug("xora_file_state-oNXwC4uT.json").as_deref(),
            Some("xora")
        );
        assert_eq!(
            parse_profile_slug("xora_file_state.oUYkpp7n.json").as_deref(),
            Some("xora")
        );
        assert_eq!(
            parse_profile_slug("xora_file_state (1).json").as_deref(),
            Some("xora")
        );
        assert_eq!(parse_profile_slug("xora_file_state_backup.json"), None);
    }
}
