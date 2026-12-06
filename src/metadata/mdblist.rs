#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::Deserialize;

use crate::storage::config::ConfigStore;

const BASE_URL: &str = "https://api.mdblist.com";

#[derive(Debug, Clone)]
pub struct MDBListAPI {
    http: Client,
    cfg: Arc<ConfigStore>,
}

#[derive(Debug, Deserialize)]
struct MdbListUserResponse {
    #[serde(default)]
    error: String,
    #[serde(default)]
    api_requests: Option<u64>,
    #[serde(default)]
    api_requests_count: Option<u64>,
}

impl MDBListAPI {
    pub fn new(cfg: Arc<ConfigStore>) -> Self {
        let http = Client::builder()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent("PutMPV/1.0")
            .build()
            .expect("reqwest client build");
        Self { http, cfg }
    }

    pub fn effective_api_key(&self) -> Result<String> {
        let local = self.cfg.mdblist_local_key();
        let putio = self.cfg.mdblist_putio_key();
        let has_local = !local.trim().is_empty();
        let has_putio = !putio.trim().is_empty();
        match (has_local, has_putio, self.cfg.mdblist_source().as_str()) {
            (false, false, _) => Err(anyhow!("no MDBList API key configured")),
            (true, false, _) => Ok(local.trim().to_string()),
            (false, true, _) => Ok(putio.trim().to_string()),
            (true, true, "putio") => Ok(putio.trim().to_string()),
            (true, true, _) => Ok(local.trim().to_string()),
        }
    }

    pub fn active_key_source_label(&self) -> Option<&'static str> {
        let local = self.cfg.mdblist_local_key();
        let putio = self.cfg.mdblist_putio_key();
        let has_local = !local.trim().is_empty();
        let has_putio = !putio.trim().is_empty();
        match (has_local, has_putio, self.cfg.mdblist_source().as_str()) {
            (false, false, _) => None,
            (true, false, _) => Some("Local key"),
            (false, true, _) => Some("Put.io shared key"),
            (true, true, "putio") => Some("Put.io shared key"),
            (true, true, _) => Some("Local key"),
        }
    }

    pub async fn test_api_key(&self) -> Result<String> {
        let source = self
            .active_key_source_label()
            .ok_or_else(|| anyhow!("No MDBList API key configured"))?;
        let key = self.effective_api_key()?;
        let resp = self
            .http
            .get(format!("{BASE_URL}/user/"))
            .query(&[("apikey", key.as_str())])
            .header("accept", "application/json")
            .send()
            .await?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            if let Ok(parsed) = serde_json::from_str::<MdbListUserResponse>(&body) {
                if !parsed.error.trim().is_empty() {
                    return Err(anyhow!("{}", parsed.error.trim()));
                }
            }
            return Err(anyhow!("MDBList returned HTTP {}", status.as_u16()));
        }

        let parsed: MdbListUserResponse = serde_json::from_str(&body)
            .map_err(|e| anyhow!("Unexpected MDBList response: {e}"))?;
        if !parsed.error.trim().is_empty() {
            return Err(anyhow!("{}", parsed.error.trim()));
        }

        Ok(format_test_success(source, &parsed))
    }
}

fn format_test_success(source: &str, user: &MdbListUserResponse) -> String {
    match (user.api_requests_count, user.api_requests) {
        (Some(used), Some(limit)) if limit > 0 => {
            format!("{source} is valid and working ({used}/{limit} daily requests used).")
        }
        _ => format!("{source} is valid and working."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config() -> (tempfile::TempDir, Arc<ConfigStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ConfigStore::for_test(dir.path().join("config.json")));
        (dir, store)
    }

    #[test]
    fn resolves_local_and_putio_keys_with_fallback() {
        let (_dir, cfg) = temp_config();
        let api = MDBListAPI::new(cfg.clone());

        assert!(api.effective_api_key().is_err());
        assert_eq!(api.active_key_source_label(), None);

        cfg.set_mdblist_putio_key("shared-123").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "shared-123");
        assert_eq!(api.active_key_source_label(), Some("Put.io shared key"));

        cfg.set_mdblist_local_key("local-456").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "local-456");
        assert_eq!(api.active_key_source_label(), Some("Local key"));

        cfg.set_mdblist_source("putio").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "shared-123");
        assert_eq!(api.active_key_source_label(), Some("Put.io shared key"));

        cfg.set_mdblist_putio_key("").unwrap();
        assert_eq!(api.effective_api_key().unwrap(), "local-456");
        assert_eq!(api.active_key_source_label(), Some("Local key"));
    }

    #[test]
    fn formats_user_quota_in_success_message() {
        let parsed: MdbListUserResponse = serde_json::from_str(
            r#"{"user_id":1,"username":"demo","api_requests":1000,"api_requests_count":42}"#,
        )
        .unwrap();
        assert_eq!(
            format_test_success("Put.io shared key", &parsed),
            "Put.io shared key is valid and working (42/1000 daily requests used)."
        );
    }
}
