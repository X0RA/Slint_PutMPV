//! Pass configuration through mpv's own parser, including profiles and quoting.
use std::{io::Write, path::PathBuf};

use anyhow::{bail, Context, Result};
use libmpv2::Mpv;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigMode {
    #[default]
    Disabled,
    File,
    Text,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MpvConfig {
    pub mode: ConfigMode,
    pub path: String,
    pub text: String,
}

impl Default for MpvConfig {
    fn default() -> Self {
        Self {
            mode: ConfigMode::Disabled,
            path: default_path().to_string_lossy().into_owned(),
            text: String::new(),
        }
    }
}

fn default_path() -> PathBuf {
    if let Some(home) = std::env::var_os("MPV_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(home).join("mpv.conf");
    }
    #[cfg(windows)]
    {
        if let Ok(exe) = std::env::current_exe() {
            let portable = exe.parent().unwrap().join("portable_config");
            if portable.is_dir() {
                return portable.join("mpv.conf");
            }
        }
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("mpv/mpv.conf");
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("mpv/mpv.conf");
    }
    let home = directories::BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("~"));
    let legacy = home.join(".mpv/mpv.conf");
    let modern = home.join(".config/mpv/mpv.conf");
    if !modern.exists() && legacy.exists() {
        legacy
    } else {
        modern
    }
}

fn expand_path(path: &str) -> Result<PathBuf> {
    let path = path.trim();
    if path.is_empty() {
        bail!("Enter the path to an mpv.conf file.");
    }
    let path = if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        directories::BaseDirs::new()
            .context("Cannot determine your home directory")?
            .home_dir()
            .join(rest)
    } else {
        PathBuf::from(path)
    };
    path.canonicalize()
        .with_context(|| format!("Cannot open {}", path.display()))
}

/// Hardware decoding plus a generous demuxer cache and reconnects suited to
/// put.io HTTP streams. `auto-safe` only enables known-good hwdec backends
/// (VideoToolbox, VA-API, NVDEC, D3D11VA) and falls back to software otherwise.
const STREAMING_DEFAULTS: &[(&str, &str)] = &[
    ("hwdec", "auto-safe"),
    // Render runs with MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME = 0 so mpv never
    // sleeps on the Slint UI thread; zeroing video-timing-offset avoids 50 ms
    // early frame presentation.
    ("video-timing-offset", "0"),
    ("cache", "yes"),
    ("demuxer-max-bytes", "200MiB"),
    ("demuxer-max-back-bytes", "100MiB"),
    ("demuxer-readahead-secs", "60"),
    ("network-timeout", "20"),
    (
        "stream-lavf-o",
        "reconnect=1,reconnect_streamed=1,reconnect_delay_max=5",
    ),
];

pub fn create_mpv(config: &MpvConfig) -> Result<Mpv> {
    // Keep the temporary file alive through initialization, then remove it. It
    // is private to this invocation, so validation cannot race with playback.
    let mut temporary = None;
    let path = match config.mode {
        ConfigMode::Disabled => None,
        ConfigMode::File => Some(expand_path(&config.path)?),
        ConfigMode::Text => {
            let mut file = tempfile::Builder::new()
                .prefix("putmpv-")
                .suffix(".conf")
                .tempfile()?;
            file.write_all(config.text.as_bytes())?;
            file.flush()?;
            let path = file.path().to_path_buf();
            temporary = Some(file);
            Some(path)
        }
    };
    let filename = path
        .as_ref()
        .map(|p| p.to_str().context("Config path is not valid UTF-8"))
        .transpose()?;
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("config", "no")?;
        // Desktop streaming defaults, applied before the user's mpv.conf so any
        // option the user sets there still wins.
        for (name, value) in STREAMING_DEFAULTS {
            init.set_option(name, *value)?;
        }
        if let Some(filename) = filename {
            init.load_config(filename)?;
        }
        // Do not let config=yes in the selected source load another config.
        init.set_option("config", "no")?;
        // The app owns the window and rendering context.
        init.set_option("vo", "libmpv")?;
        init.set_option("terminal", "no")?;
        Ok(())
    })
    .context("Could not initialize mpv with this configuration")?;
    // Reset runtime aid/sid overrides on every new file so a remembered track or
    // explicit "Off" never leaks into unrelated files; user mpv.conf defaults stay intact.
    let reset_all = mpv
        .get_property::<String>("reset-on-next-file")
        .is_ok_and(|v| v.split(',').any(|item| item.trim() == "all"));
    if !reset_all {
        let _ = mpv.command("change-list", &["reset-on-next-file", "append", "aid"]);
        let _ = mpv.command("change-list", &["reset-on-next-file", "append", "sid"]);
    }
    drop(temporary);
    Ok(mpv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_parser_loads_text_and_file_and_keeps_embedded_output() {
        let text =
            "# pasted config\nspeed=1.5\nsub-font=\"Example Font\"\nvo=null\n[slower]\nspeed=0.5\n";
        let config = MpvConfig {
            mode: ConfigMode::Text,
            text: text.into(),
            ..Default::default()
        };
        let mpv = create_mpv(&config).unwrap();
        assert_eq!(mpv.get_property::<f64>("speed").unwrap(), 1.5);
        assert_eq!(
            mpv.get_property::<String>("sub-font").unwrap(),
            "Example Font"
        );
        assert_eq!(mpv.get_property::<String>("vo").unwrap(), "libmpv");
        mpv.command("apply-profile", &["slower"]).unwrap();
        assert_eq!(mpv.get_property::<f64>("speed").unwrap(), 0.5);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"speed=1.75\n").unwrap();
        let config = MpvConfig {
            mode: ConfigMode::File,
            path: file.path().to_str().unwrap().into(),
            ..config
        };
        let mpv = create_mpv(&config).unwrap();
        assert_eq!(mpv.get_property::<f64>("speed").unwrap(), 1.75);
        let mpv = create_mpv(&MpvConfig {
            mode: ConfigMode::Disabled,
            ..config
        })
        .unwrap();
        assert_eq!(mpv.get_property::<f64>("speed").unwrap(), 1.0);
    }

    #[test]
    fn old_settings_default_to_disabled_and_missing_files_report_errors() {
        let config: crate::storage::config::ConfigFile = serde_json::from_str("{}").unwrap();
        assert_eq!(config.mpv_config.mode, ConfigMode::Disabled);
        let config = MpvConfig {
            mode: ConfigMode::File,
            path: String::new(),
            ..Default::default()
        };
        assert!(create_mpv(&config).is_err());
        let encoded = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<MpvConfig>(&encoded).unwrap(), config);
    }

    #[test]
    fn streaming_defaults_apply_but_user_config_wins() {
        let mpv = create_mpv(&MpvConfig::default()).unwrap();
        assert_eq!(mpv.get_property::<String>("hwdec").unwrap(), "auto-safe");
        assert_eq!(mpv.get_property::<f64>("network-timeout").unwrap(), 20.0);
        assert_eq!(
            mpv.get_property::<f64>("demuxer-readahead-secs").unwrap(),
            60.0
        );
        let mpv = create_mpv(&MpvConfig {
            mode: ConfigMode::Text,
            text: "hwdec=no\nnetwork-timeout=5\n".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mpv.get_property::<String>("hwdec").unwrap(), "no");
        assert_eq!(mpv.get_property::<f64>("network-timeout").unwrap(), 5.0);
    }

    #[test]
    fn resets_aid_and_sid_on_next_file_while_preserving_user_config() {
        let mpv = create_mpv(&MpvConfig::default()).unwrap();
        let reset = mpv.get_property::<String>("reset-on-next-file").unwrap();
        let items: Vec<&str> = reset.split(',').map(str::trim).collect();
        assert!(items.contains(&"aid"), "reset-on-next-file was {reset:?}");
        assert!(items.contains(&"sid"), "reset-on-next-file was {reset:?}");

        let mpv_all = create_mpv(&MpvConfig {
            mode: ConfigMode::Text,
            text: "reset-on-next-file=all\n".into(),
            ..Default::default()
        })
        .unwrap();
        let reset_all = mpv_all
            .get_property::<String>("reset-on-next-file")
            .unwrap();
        assert_eq!(reset_all.trim(), "all");
    }
}
