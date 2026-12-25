use serde::Deserialize;

use super::client::{ApiError, PutioClient};

#[derive(Debug, Deserialize)]
struct DownloadUrlResponse {
    url: String,
}

pub async fn resolve_play_url(
    client: &PutioClient,
    token: &str,
    file_id: u64,
) -> Result<String, ApiError> {
    let url = format!("https://api.put.io/v2/files/{file_id}/url");
    let resp = client
        .get_json::<DownloadUrlResponse>(&url, Some(token))
        .await?;
    Ok(resp.url)
}

pub fn fallback_mp4_stream_url(token: &str, file_id: u64) -> String {
    player_url(token, file_id, "mp4/stream")
}

/// The original file, without having to ask for a link first.
pub fn original_stream_url(token: &str, file_id: u64) -> String {
    player_url(token, file_id, "download")
}

fn player_url(token: &str, file_id: u64, endpoint: &str) -> String {
    // mpv opens this URL directly without our Authorization header. Keep it out of logs.
    let mut url = reqwest::Url::parse(&format!("https://api.put.io/v2/files/{file_id}/{endpoint}"))
        .expect("valid put.io endpoint");
    url.query_pairs_mut().append_pair("oauth_token", token);
    url.into()
}
