use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// 0.0 – 1.0
    pub volume: f32,
    /// "dark" | "light"
    pub theme: String,
    /// CSS colour, e.g. "#e2703a"
    pub accent: String,
    /// Where downloaded songs go. Empty = default (Music/Rusty Record).
    pub download_dir: String,
    /// Closing the window keeps music playing in the tray (window is destroyed to free RAM).
    pub close_to_tray: bool,
    /// Minimizing sends the app to the tray and destroys the window to free RAM.
    pub minimize_to_tray: bool,
    /// Listen to keyboard media keys (play/pause, next, previous).
    pub media_keys: bool,
    /// Keep the mini player above other windows.
    pub mini_on_top: bool,
    pub shuffle: bool,
    /// "off" | "all" | "one"
    pub repeat: String,
    /// Automatically make a playlist when downloading a YouTube playlist.
    pub playlist_from_download: bool,
    /// Seconds songs fade into each other. 0 = off (songs play back to back, no gap).
    pub crossfade_secs: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            volume: 0.7,
            theme: "dark".into(),
            accent: "#e2703a".into(),
            download_dir: String::new(),
            close_to_tray: true,
            minimize_to_tray: true,
            media_keys: true,
            mini_on_top: true,
            shuffle: false,
            repeat: "off".into(),
            playlist_from_download: true,
            crossfade_secs: 0,
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn download_dir_or(&self, default: &Path) -> PathBuf {
        if self.download_dir.trim().is_empty() {
            default.to_path_buf()
        } else {
            PathBuf::from(self.download_dir.trim())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossfade_is_off_by_default_and_for_old_settings_files() {
        assert_eq!(Settings::default().crossfade_secs, 0);
        let old: Settings = serde_json::from_str(r#"{"volume":0.5,"theme":"light"}"#).unwrap();
        assert_eq!(old.crossfade_secs, 0);
        assert_eq!(old.theme, "light");
        let on: Settings = serde_json::from_str(r#"{"crossfadeSecs":6}"#).unwrap();
        assert_eq!(on.crossfade_secs, 6);
    }
}
