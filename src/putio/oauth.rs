use serde::Deserialize;

use super::client::{ApiError, PutioClient};

#[derive(Debug, Deserialize)]
struct OobCodeResponse {
    code: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    oauth_token: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    error_message: Option<String>,
}

#[derive(Debug)]
pub enum PollResult {
    Pending,
    Token(String),
}

pub async fn get_device_code(client: &PutioClient, app_id: u32) -> Result<String, ApiError> {
    let url = format!("https://api.put.io/v2/oauth2/oob/code?app_id={app_id}");
    let resp: OobCodeResponse = client.get_json(&url, None).await?;
    Ok(resp.code)
}

pub async fn poll_token(client: &PutioClient, code: &str) -> Result<PollResult, ApiError> {
    let url = format!("https://api.put.io/v2/oauth2/oob/code/{code}");
    let resp: TokenResponse = client.get_json(&url, None).await?;
    match resp.status.as_str() {
        "OK" => match resp.oauth_token {
            Some(t) if !t.is_empty() => Ok(PollResult::Token(t)),
            _ => Ok(PollResult::Pending),
        },
        "ERROR" => {
            let msg = resp
                .error_message
                .unwrap_or_else(|| "unknown put.io error".into());
            Err(ApiError::Http(reqwest::StatusCode::BAD_REQUEST, msg))
        }
        _ => Ok(PollResult::Pending),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountStorageInfo {
    pub disk_used: u64,
    pub disk_size: u64,
    pub disk_avail: u64,
    pub trash_size: u64,
}

#[derive(Debug, Deserialize)]
struct AccountInfoResponse {
    #[serde(default)]
    info: AccountInfoBody,
}

#[derive(Debug, Default, Deserialize)]
struct AccountInfoBody {
    #[serde(default)]
    disk: AccountDiskInfo,
    #[serde(default)]
    trash_size: u64,
}

#[derive(Debug, Default, Deserialize)]
struct AccountDiskInfo {
    #[serde(default)]
    used: u64,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    avail: u64,
}

pub async fn fetch_account_storage(
    client: &PutioClient,
    token: &str,
) -> Result<Option<AccountStorageInfo>, ApiError> {
    let url = "https://api.put.io/v2/account/info";
    match client
        .get_json::<AccountInfoResponse>(url, Some(token))
        .await
    {
        Ok(resp) => Ok(Some(AccountStorageInfo {
            disk_used: resp.info.disk.used,
            disk_size: resp.info.disk.size,
            disk_avail: resp.info.disk.avail,
            trash_size: resp.info.trash_size,
        })),
        Err(ApiError::Unauthorized) => Ok(None),
        Err(e) => Err(e),
    }
}
