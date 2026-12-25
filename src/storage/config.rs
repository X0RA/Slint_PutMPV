use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{config_dir, read_json_or_quarantine, write_atomic};
use crate::player::settings::SavedSettings;

pub const DEFAULT_PUT_CLIENT_ID: u32 = 8275;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigFile {
    #[serde(default)]
    pub mpv_config: crate::player::configuration::MpvConfig,
    #[serde(default, skip_serializing_if = "SavedSettings::is_empty")]
    pub player_settings: SavedSettings,
    #[serde(default = "default_client_id")]
    pub put_client_id: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub oauth_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tmdb_api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tmdb_api_key_putio: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tmdb_api_key_source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mdblist_api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mdblist_api_key_putio: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mdblist_api_key_source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_state_sync_profile_slug: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_state_sync_profile_name: String,
    /// Discover provider picked by the user: 0 = TMDB, 1 = MDBList.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discover_provider: Option<i32>,
    #[serde(default)]
    pub files_mode: i32,
    #[serde(default)]
    pub files_sort: i32,
    #[serde(default = "default_files_sort_descending")]
    pub files_sort_descending: bool,
    /// Saved under a new key so the old default of "off", already written to existing
    /// configs, does not carry over.
    #[serde(default = "default_auto_fetch_metadata")]
    pub auto_fetch_metadata: bool,
    #[serde(default)]
    pub watchlist_enabled: bool,
    #[serde(default)]
    pub show_discover: bool,
    #[serde(default = "default_show_downloads")]
    pub show_downloads: bool,
    /// Folder downloads are saved to. Empty until one is chosen.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub library_dir: String,
    #[serde(default = "default_downloads_at_once")]
    pub downloads_at_once: usize,
    /// Connections used for each download.
    #[serde(default = "default_download_connections")]
    pub download_connections: usize,
    /// In MB per second for all downloads together, zero for no limit.
    #[serde(default)]
    pub download_speed_limit_mb: u32,
    #[serde(default = "default_show_episode_skip_buttons")]
    pub show_episode_skip_buttons: bool,
    /// Navigation as a bar across the top instead of the left sidebar.
    #[serde(default = "default_top_nav")]
    pub top_nav: bool,
}

fn default_client_id() -> u32 {
    DEFAULT_PUT_CLIENT_ID
}

fn default_files_sort_descending() -> bool {
    true
}

fn default_show_episode_skip_buttons() -> bool {
    true
}

fn default_show_downloads() -> bool {
    true
}

fn default_downloads_at_once() -> usize {
    2
}

fn default_download_connections() -> usize {
    4
}

fn default_auto_fetch_metadata() -> bool {
    true
}

fn default_top_nav() -> bool {
    true
}

/// The put.io shared key is used unless "Local key" was chosen.
fn key_source(saved: &str) -> String {
    if saved == "local" { "local" } else { "putio" }.to_string()
}

impl Default for ConfigFile {
    fn default() -> Self {
        Self {
            mpv_config: Default::default(),
            player_settings: SavedSettings::default(),
            put_client_id: DEFAULT_PUT_CLIENT_ID,
            oauth_token: String::new(),
            tmdb_api_key: String::new(),
            tmdb_api_key_putio: String::new(),
            tmdb_api_key_source: String::new(),
            mdblist_api_key: String::new(),
            mdblist_api_key_putio: String::new(),
            mdblist_api_key_source: String::new(),
            file_state_sync_profile_slug: String::new(),
            file_state_sync_profile_name: String::new(),
            discover_provider: None,
            files_mode: 0,
            files_sort: 0,
            files_sort_descending: true,
            auto_fetch_metadata: true,
            watchlist_enabled: false,
            show_discover: false,
            show_downloads: true,
            library_dir: String::new(),
            downloads_at_once: default_downloads_at_once(),
            download_connections: default_download_connections(),
            download_speed_limit_mb: 0,
            show_episode_skip_buttons: true,
            top_nav: true,
        }
    }
}

/// `config.json` holds the put.io OAuth token and TMDB API keys, so it must not
/// be readable by other local users.
fn write_config(path: &Path, cfg: &ConfigFile) -> Result<()> {
    write_atomic(path, cfg)?;
    restrict_permissions(path)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[derive(Debug)]
pub struct ConfigStore {
    path: PathBuf,
    inner: Mutex<ConfigFile>,
}

impl ConfigStore {
    #[cfg(test)]
    pub(crate) fn for_test(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(ConfigFile::default()),
        }
    }

    pub fn mpv_config(&self) -> crate::player::configuration::MpvConfig {
        self.inner.lock().unwrap().mpv_config.clone()
    }

    pub fn set_mpv_config(&self, settings: crate::player::configuration::MpvConfig) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut next = guard.clone();
        next.mpv_config = settings;
        write_config(&self.path, &next)?;
        *guard = next;
        Ok(())
    }

    pub fn player_settings(&self) -> SavedSettings {
        self.inner.lock().unwrap().player_settings.clone()
    }

    pub fn set_player_settings(&self, settings: SavedSettings) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut next = guard.clone();
        next.player_settings = settings;
        write_config(&self.path, &next)?;
        *guard = next;
        Ok(())
    }

    pub fn load() -> Result<Self> {
        let path = config_dir()?.join("config.json");
        let mut cfg: ConfigFile = read_json_or_quarantine(&path)?;
        if cfg.put_client_id == 0 {
            cfg.put_client_id = DEFAULT_PUT_CLIENT_ID;
        }
        if path.exists() {
            // Tighten files written by older versions with the default umask.
            if let Err(err) = restrict_permissions(&path) {
                tracing::warn!(
                    "could not restrict permissions on {}: {err:#}",
                    path.display()
                );
            }
        } else {
            write_config(&path, &cfg)?;
        }
        Ok(Self {
            path,
            inner: Mutex::new(cfg),
        })
    }

    fn update(&self, edit: impl FnOnce(&mut ConfigFile)) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut next = guard.clone();
        edit(&mut next);
        write_config(&self.path, &next)?;
        *guard = next;
        Ok(())
    }

    pub fn oauth_token(&self) -> String {
        self.inner.lock().unwrap().oauth_token.clone()
    }

    pub fn put_client_id(&self) -> u32 {
        self.inner.lock().unwrap().put_client_id
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    pub fn discover_provider(&self) -> Option<i32> {
        self.inner.lock().unwrap().discover_provider
    }

    pub fn set_discover_provider(&self, provider: i32) -> Result<()> {
        self.update(|guard| {
            guard.discover_provider = Some(provider);
        })
    }

    pub fn set_oauth_token(&self, token: &str) -> Result<()> {
        self.update(|guard| {
            guard.oauth_token = token.to_string();
        })
    }

    pub fn clear_oauth_token(&self) -> Result<()> {
        self.update(|guard| {
            guard.oauth_token.clear();
            guard.file_state_sync_profile_slug.clear();
            guard.file_state_sync_profile_name.clear();
        })
    }

    pub fn tmdb_local_key(&self) -> String {
        self.inner.lock().unwrap().tmdb_api_key.clone()
    }

    pub fn set_tmdb_local_key(&self, key: &str) -> Result<()> {
        self.update(|guard| {
            guard.tmdb_api_key = key.to_string();
        })
    }

    pub fn tmdb_putio_key(&self) -> String {
        self.inner.lock().unwrap().tmdb_api_key_putio.clone()
    }

    pub fn set_tmdb_putio_key(&self, key: &str) -> Result<()> {
        self.update(|guard| {
            guard.tmdb_api_key_putio = key.to_string();
        })
    }

    pub fn tmdb_source(&self) -> String {
        key_source(&self.inner.lock().unwrap().tmdb_api_key_source)
    }

    pub fn set_tmdb_source(&self, source: &str) -> Result<()> {
        let source = if source == "putio" { "putio" } else { "local" };
        self.update(|guard| {
            guard.tmdb_api_key_source = source.to_string();
        })
    }

    pub fn mdblist_local_key(&self) -> String {
        self.inner.lock().unwrap().mdblist_api_key.clone()
    }

    pub fn set_mdblist_local_key(&self, key: &str) -> Result<()> {
        self.update(|guard| {
            guard.mdblist_api_key = key.to_string();
        })
    }

    pub fn mdblist_putio_key(&self) -> String {
        self.inner.lock().unwrap().mdblist_api_key_putio.clone()
    }

    pub fn set_mdblist_putio_key(&self, key: &str) -> Result<()> {
        self.update(|guard| {
            guard.mdblist_api_key_putio = key.to_string();
        })
    }

    pub fn mdblist_source(&self) -> String {
        key_source(&self.inner.lock().unwrap().mdblist_api_key_source)
    }

    pub fn set_mdblist_source(&self, source: &str) -> Result<()> {
        let source = if source == "putio" { "putio" } else { "local" };
        self.update(|guard| {
            guard.mdblist_api_key_source = source.to_string();
        })
    }

    pub fn file_state_sync_profile(&self) -> (String, String) {
        let guard = self.inner.lock().unwrap();
        (
            guard.file_state_sync_profile_slug.clone(),
            guard.file_state_sync_profile_name.clone(),
        )
    }

    pub fn set_file_state_sync_profile(&self, slug: &str, name: &str) -> Result<()> {
        self.update(|guard| {
            guard.file_state_sync_profile_slug = slug.to_string();
            guard.file_state_sync_profile_name = name.to_string();
        })
    }

    pub fn clear_file_state_sync_profile(&self) -> Result<()> {
        self.update(|guard| {
            guard.file_state_sync_profile_slug.clear();
            guard.file_state_sync_profile_name.clear();
        })
    }

    pub fn files_mode(&self) -> i32 {
        match self.inner.lock().unwrap().files_mode {
            1 => 1,
            _ => 0,
        }
    }

    pub fn set_files_mode(&self, mode: i32) -> Result<()> {
        self.update(|guard| {
            guard.files_mode = if mode == 1 { 1 } else { 0 };
        })
    }

    pub fn files_sort(&self) -> i32 {
        let sort = self.inner.lock().unwrap().files_sort;
        match sort {
            1..=4 => sort,
            _ => 0,
        }
    }

    pub fn set_files_sort(&self, sort: i32) -> Result<()> {
        self.update(|guard| {
            guard.files_sort = if (1..=4).contains(&sort) { sort } else { 0 };
        })
    }

    pub fn files_sort_descending(&self) -> bool {
        self.inner.lock().unwrap().files_sort_descending
    }

    pub fn set_files_sort_descending(&self, descending: bool) -> Result<()> {
        self.update(|guard| {
            guard.files_sort_descending = descending;
        })
    }

    pub fn auto_metadata_fetch(&self) -> bool {
        self.inner.lock().unwrap().auto_fetch_metadata
    }

    pub fn set_auto_metadata_fetch(&self, enabled: bool) -> Result<()> {
        self.update(|guard| {
            guard.auto_fetch_metadata = enabled;
        })
    }

    pub fn reset_to_defaults(&self) -> Result<()> {
        self.update(|guard| {
            *guard = ConfigFile::default();
        })
    }

    pub fn watchlist_enabled(&self) -> bool {
        self.inner.lock().unwrap().watchlist_enabled
    }

    pub fn set_watchlist_enabled(&self, enabled: bool) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut updated = guard.clone();
        updated.watchlist_enabled = enabled;
        write_config(&self.path, &updated)?;
        *guard = updated;
        Ok(())
    }

    pub fn show_discover(&self) -> bool {
        self.inner.lock().unwrap().show_discover
    }

    pub fn set_show_discover(&self, enabled: bool) -> Result<()> {
        self.update(|guard| guard.show_discover = enabled)
    }

    pub fn show_downloads(&self) -> bool {
        self.inner.lock().unwrap().show_downloads
    }

    pub fn set_show_downloads(&self, enabled: bool) -> Result<()> {
        self.update(|guard| guard.show_downloads = enabled)
    }

    pub fn downloads_at_once(&self) -> usize {
        self.inner.lock().unwrap().downloads_at_once.clamp(1, 5)
    }

    pub fn set_downloads_at_once(&self, count: usize) -> Result<()> {
        self.update(|guard| guard.downloads_at_once = count.clamp(1, 5))
    }

    pub fn download_connections(&self) -> usize {
        self.inner.lock().unwrap().download_connections.clamp(1, 16)
    }

    pub fn set_download_connections(&self, count: usize) -> Result<()> {
        self.update(|guard| guard.download_connections = count.clamp(1, 16))
    }

    pub fn download_speed_limit_mb(&self) -> u32 {
        self.inner.lock().unwrap().download_speed_limit_mb
    }

    /// In bytes per second, zero for no limit.
    pub fn download_speed_limit(&self) -> u64 {
        u64::from(self.download_speed_limit_mb()) * 1024 * 1024
    }

    pub fn set_download_speed_limit_mb(&self, megabytes: u32) -> Result<()> {
        self.update(|guard| guard.download_speed_limit_mb = megabytes)
    }

    /// Where downloads go, once the user has chosen a folder.
    pub fn library_dir(&self) -> Option<PathBuf> {
        let guard = self.inner.lock().unwrap();
        (!guard.library_dir.is_empty()).then(|| PathBuf::from(&guard.library_dir))
    }

    pub fn set_library_dir(&self, dir: &Path) -> Result<()> {
        let dir = dir
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("the folder name contains unsupported characters"))?;
        self.update(|guard| guard.library_dir = dir.to_owned())
    }

    pub fn show_episode_skip_buttons(&self) -> bool {
        self.inner.lock().unwrap().show_episode_skip_buttons
    }

    pub fn set_show_episode_skip_buttons(&self, enabled: bool) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut updated = guard.clone();
        updated.show_episode_skip_buttons = enabled;
        write_config(&self.path, &updated)?;
        *guard = updated;
        Ok(())
    }

    pub fn top_nav(&self) -> bool {
        self.inner.lock().unwrap().top_nav
    }

    pub fn set_top_nav(&self, enabled: bool) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let mut updated = guard.clone();
        updated.top_nav = enabled;
        write_config(&self.path, &updated)?;
        *guard = updated;
        Ok(())
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    #[test]
    fn discover_and_watchlist_are_off_until_turned_on() {
        let upgraded: ConfigFile = serde_json::from_str("{}").unwrap();
        for cfg in [upgraded, ConfigFile::default()] {
            assert!(!cfg.show_discover);
            assert!(!cfg.watchlist_enabled);
        }
    }

    #[test]
    fn top_bar_unless_the_sidebar_was_chosen() {
        let upgraded: ConfigFile = serde_json::from_str("{}").unwrap();
        assert!(upgraded.top_nav);
        assert!(ConfigFile::default().top_nav);
        let chosen: ConfigFile = serde_json::from_str(r#"{"top_nav":false}"#).unwrap();
        assert!(!chosen.top_nav);
    }
}

#[cfg(test)]
mod metadata_default_tests {
    use super::*;

    #[test]
    fn auto_fetch_is_on_unless_switched_off() {
        let upgraded: ConfigFile =
            serde_json::from_str(r#"{"auto_metadata_fetch":false}"#).unwrap();
        assert!(upgraded.auto_fetch_metadata);
        assert!(ConfigFile::default().auto_fetch_metadata);
        let chosen: ConfigFile = serde_json::from_str(r#"{"auto_fetch_metadata":false}"#).unwrap();
        assert!(!chosen.auto_fetch_metadata);
    }
}

#[cfg(test)]
mod player_settings_tests {
    use super::*;
    use crate::player::settings::{Session, VideoSettings};
    use crate::storage::read_json;

    #[test]
    fn mpv_configuration_persists_both_sources_and_failed_save_keeps_committed_settings() {
        use crate::player::configuration::{ConfigMode, MpvConfig};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::for_test(path.clone());
        let settings = MpvConfig {
            mode: ConfigMode::Text,
            path: "/custom/mpv.conf".into(),
            text: "# keep comments\nspeed=1.25\n".into(),
        };
        store.set_mpv_config(settings.clone()).unwrap();
        let disk: ConfigFile = read_json(&path).unwrap().unwrap();
        assert_eq!(disk.mpv_config, settings);
        let disabled = MpvConfig {
            mode: ConfigMode::Disabled,
            ..settings.clone()
        };
        store.set_mpv_config(disabled.clone()).unwrap();
        assert_eq!(store.mpv_config(), disabled);
        assert_eq!(
            read_json::<ConfigFile>(&path).unwrap().unwrap().mpv_config,
            disabled
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(store.set_mpv_config(settings).is_err());
        assert_eq!(store.mpv_config(), disabled);
    }

    #[test]
    fn player_settings_round_trip_and_unlock_remove_saved_sections() {
        let dir = std::env::temp_dir().join(format!(
            "putmpv-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let store = ConfigStore {
            path: path.clone(),
            inner: Mutex::new(ConfigFile::default()),
        };
        let mut session = Session::default();
        session.values.video.speed = 1.5;
        session.values.audio.delay = 0.5;
        session.locked[0] = true;
        store.set_player_settings(session.saved()).unwrap();
        let cfg: ConfigFile = read_json(&path).unwrap().unwrap();
        assert_eq!(cfg.player_settings.video.unwrap().speed, 1.5);
        assert!(cfg.player_settings.audio.is_none());
        assert_eq!(session.values.audio.delay, 0.5);
        session.reset(0);
        store.set_player_settings(session.saved()).unwrap();
        assert_eq!(
            store.player_settings().video,
            Some(VideoSettings::default())
        );
        session.locked[0] = false;
        store.set_player_settings(session.saved()).unwrap();
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(!json.contains("player_settings"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_player_settings_save_does_not_change_committed_config() {
        let dir = std::env::temp_dir().join(format!(
            "putmpv-settings-failure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory at the destination makes atomic rename fail on every platform.
        let store = ConfigStore {
            path: dir.clone(),
            inner: Mutex::new(ConfigFile::default()),
        };
        let saved = SavedSettings {
            video: Some(VideoSettings::default()),
            ..SavedSettings::default()
        };
        assert!(store.set_player_settings(saved).is_err());
        assert!(store.player_settings().is_empty());
        let tmp = dir.parent().unwrap().join(format!(
            ".{}.tmp",
            dir.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_file(tmp);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mdblist_keys_and_source_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::for_test(path.clone());

        assert_eq!(store.tmdb_source(), "putio");
        assert_eq!(store.mdblist_source(), "putio");
        store.set_mdblist_local_key("local-key").unwrap();
        store.set_mdblist_putio_key("shared-key").unwrap();
        store.set_mdblist_source("putio").unwrap();

        let persisted: ConfigFile = read_json_or_quarantine(&path).unwrap();
        assert_eq!(persisted.mdblist_api_key, "local-key");
        assert_eq!(persisted.mdblist_api_key_putio, "shared-key");
        assert_eq!(persisted.mdblist_api_key_source, "putio");

        store.set_mdblist_source("unexpected").unwrap();
        assert_eq!(store.mdblist_source(), "local");
    }
}

#[cfg(all(test, unix))]
mod permission_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn config_json_is_written_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = ConfigStore::for_test(path.clone());
        store.set_oauth_token("secret-token").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // A loosened file is tightened again on the next save.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.set_tmdb_local_key("tmdb-key").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
