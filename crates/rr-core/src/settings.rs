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
    /// Before a download, check (at most once a day) for a newer yt-dlp and update it.
    pub auto_update_downloader: bool,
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
            auto_update_downloader: true,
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
