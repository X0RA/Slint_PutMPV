use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::client::{ApiError, PutioClient};
use super::types::{DirectoryNode, PutIoFile, UnifiedDirectoryTree};

const MAX_CONCURRENT: usize = 8;
const LIST_URL: &str = "https://api.put.io/v2/files/list";

#[derive(Deserialize)]
struct ListPage {
    files: Vec<PutIoFile>,
    cursor: Option<String>,
}

fn first_page_url(parent_id: u64) -> String {
    format!("{LIST_URL}?parent_id={parent_id}&per_page=1000")
}

#[derive(Debug, Deserialize)]
pub struct ListFilesResponse {
    #[serde(default)]
    pub files: Vec<PutIoFile>,
}

pub async fn list_folder(
    client: &PutioClient,
    token: &str,
    parent_id: u64,
) -> Result<ListFilesResponse, ApiError> {
    let mut page: ListPage = client
        .get_json(&first_page_url(parent_id), Some(token))
        .await?;
    let mut files = Vec::new();
    let mut seen_cursors = HashSet::new();
    loop {
        files.extend(page.files);
        let Some(cursor) = page.cursor.filter(|c| !c.is_empty()) else {
            return Ok(ListFilesResponse { files });
        };
        if !seen_cursors.insert(cursor.clone()) {
            return Err(ApiError::PaginationLimit);
        }
        page = client
            .post_form(
                "https://api.put.io/v2/files/list/continue",
                token,
                &[("cursor", cursor)],
            )
            .await?;
    }
}

pub async fn build_tree(
    client: PutioClient,
    token: String,
) -> Result<UnifiedDirectoryTree, ApiError> {
    let total_folders = Arc::new(AtomicU64::new(0));
    let total_files = Arc::new(AtomicU64::new(0));
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT));
    let token = Arc::new(token);

    let root = build_node(
        client.clone(),
        token.clone(),
        None,
        0,
        sem,
        total_folders.clone(),
        total_files.clone(),
    )
    .await?;

    Ok(UnifiedDirectoryTree {
        root,
        last_refresh: Some(now_iso8601()),
        total_folders: total_folders.load(Ordering::Relaxed),
        total_files: total_files.load(Ordering::Relaxed),
    })
}

/// List one folder and everything below it, straight from put.io.
pub async fn list_subtree(
    client: PutioClient,
    token: String,
    folder: PutIoFile,
) -> Result<DirectoryNode, ApiError> {
    let parent_id = folder.id;
    build_node(
        client,
        Arc::new(token),
        Some(folder),
        parent_id,
        Arc::new(Semaphore::new(MAX_CONCURRENT)),
        Arc::default(),
        Arc::default(),
    )
    .await
}

fn now_iso8601() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("@{secs}")
}

fn is_transient(error: &ApiError) -> bool {
    match error {
        ApiError::Transport(err) => {
            err.is_timeout()
                || err.is_connect()
                || err.is_body()
                || err.is_request()
                || err.is_decode()
        }
        ApiError::Http(status, _) => {
            status.is_server_error()
                || *status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || *status == reqwest::StatusCode::REQUEST_TIMEOUT
        }
        _ => false,
    }
}

async fn collect_children(
    mut set: JoinSet<Result<(usize, DirectoryNode), ApiError>>,
) -> Result<Vec<DirectoryNode>, ApiError> {
    let mut children = vec![None; set.len()];
    while let Some(joined) = set.join_next().await {
        let (idx, node) = joined??;
        children[idx] = Some(node);
    }
    Ok(children.into_iter().flatten().collect())
}

fn build_node<'a>(
    client: PutioClient,
    token: Arc<String>,
    self_file: Option<PutIoFile>,
    parent_id: u64,
    sem: Arc<Semaphore>,
    total_folders: Arc<AtomicU64>,
    total_files: Arc<AtomicU64>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<DirectoryNode, ApiError>> + Send + 'a>>
{
    Box::pin(async move {
        let mut retries = 0;
        let resp = loop {
            let permit = sem.acquire().await.expect("semaphore");
            let result = list_folder(&client, &token, parent_id).await;
            drop(permit);
            match result {
                Err(err) if retries < 2 && is_transient(&err) => {
                    retries += 1;
                    tokio::time::sleep(Duration::from_millis(150 * retries)).await;
                }
                other => break other?,
            }
        };

        let mut folders = Vec::new();
        let mut files = Vec::new();
        for f in resp.files {
            if f.file_type == "FOLDER" {
                total_folders.fetch_add(1, Ordering::Relaxed);
                folders.push(f);
            } else {
                total_files.fetch_add(1, Ordering::Relaxed);
                files.push(f);
            }
        }

        let mut set: JoinSet<Result<(usize, DirectoryNode), ApiError>> = JoinSet::new();
        for (idx, folder) in folders.iter().enumerate() {
            let client = client.clone();
            let token = token.clone();
            let sem = sem.clone();
            let tf = total_folders.clone();
            let tfi = total_files.clone();
            let folder_clone = folder.clone();
            let folder_id = folder.id;
            set.spawn(async move {
                let node =
                    build_node(client, token, Some(folder_clone), folder_id, sem, tf, tfi).await?;
                Ok((idx, node))
            });
        }

        let children = collect_children(set).await?;

        Ok(DirectoryNode {
            file: self_file,
            children,
            files,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_page_requests_only_parent_and_page_size() {
        assert_eq!(
            first_page_url(42),
            "https://api.put.io/v2/files/list?parent_id=42&per_page=1000"
        );
    }

    #[test]
    fn parses_continuation_and_terminal_pages() {
        let first: ListPage =
            serde_json::from_str(r#"{"files":[{"id":7}],"cursor":"next"}"#).unwrap();
        assert_eq!(first.files[0].id, 7);
        assert_eq!(first.cursor.as_deref(), Some("next"));
        let last: ListPage = serde_json::from_str(r#"{"files":[{"id":8}],"cursor":null}"#).unwrap();
        assert_eq!(last.files[0].id, 8);
        assert!(last.cursor.is_none());
        assert!(serde_json::from_str::<ListPage>(r#"{"cursor":null}"#).is_err());
    }

    #[tokio::test]
    async fn failed_child_aborts_partial_tree() {
        let mut children = JoinSet::new();
        children.spawn(async { Ok((0, DirectoryNode::default())) });
        children.spawn(async {
            Err(ApiError::Http(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                String::new(),
            ))
        });
        assert!(matches!(
            collect_children(children).await,
            Err(ApiError::Http(reqwest::StatusCode::SERVICE_UNAVAILABLE, _))
        ));
    }

    #[tokio::test]
    async fn child_unauthorized_reaches_caller_without_retry() {
        assert!(!is_transient(&ApiError::Unauthorized));
        let mut children = JoinSet::new();
        children.spawn(async { Err(ApiError::Unauthorized) });
        assert!(matches!(
            collect_children(children).await,
            Err(ApiError::Unauthorized)
        ));
    }
}
