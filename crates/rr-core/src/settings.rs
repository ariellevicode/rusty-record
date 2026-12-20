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
    /// Where downloaded songs go. Empty = default (a "Songs" folder next to the
    /// app on Windows when that folder is writable, otherwise Music/Rusty Record).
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
    /// Seconds songs fade into each other. 0 = off (songs play back to back, no gap).
    pub crossfade_secs: u32,
    /// Look for a new Rusty Record version at startup and once a day.
    pub auto_update: bool,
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
            crossfade_secs: 0,
            auto_update: true,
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

    /// Settings sent from the Settings page, with the fields the player bar
    /// owns (volume, shuffle, repeat) kept from `current`. The page holds a
    /// copy loaded at startup, so without this, changing any setting would
    /// undo a repeat or volume change made since.
    pub fn keeping_player_fields(mut self, current: &Settings) -> Settings {
        self.volume = current.volume;
        self.shuffle = current.shuffle;
        self.repeat = current.repeat.clone();
        self
    }

    /// Take the repeat mode from the player, wherever it was changed (the
    /// app, the Windows media overlay, an Android notification or headset).
    /// Returns `true` when it changed and the settings need saving.
    pub fn sync_repeat(&mut self, repeat: crate::Repeat) -> bool {
        if self.repeat == repeat.as_str() {
            return false;
        }
        self.repeat = repeat.as_str().into();
        true
    }

    pub fn download_dir_or(&self, default: &Path) -> PathBuf {
        if self.download_dir.trim().is_empty() {
            default.to_path_buf()
        } else {
            PathBuf::from(self.download_dir.trim())
        }
    }
}

/// Name of the folder, next to the app's own files, that downloads go to by default.
pub const APP_SONGS_DIR: &str = "Songs";

/// Returns `dir` if it exists (or can be created) and the app can write files in it.
/// Used to check that the folder next to the app is usable before making it the
/// default; e.g. an install under Program Files is not writable without admin.
pub fn usable_dir(dir: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let probe = dir.join(".rusty-record-write-test");
    std::fs::write(&probe, b"").ok()?;
    let _ = std::fs::remove_file(&probe);
    Some(dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rr-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn saving_the_settings_page_keeps_the_loop_setting() {
        let page_copy = Settings::default(); // loaded at startup: repeat off
        let mut current = Settings::default();
        current.repeat = "one".into();
        current.volume = 0.3;
        current.shuffle = true;
        let mut edited = page_copy.clone();
        edited.theme = "light".into();
        let saved = edited.keeping_player_fields(&current);
        assert_eq!(saved.theme, "light");
        assert_eq!(saved.repeat, "one");
        assert_eq!(saved.volume, 0.3);
        assert!(saved.shuffle);
    }

    #[test]
    fn repeat_from_the_player_is_saved_and_reloaded() {
        let dir = scratch("repeat");
        let path = dir.join("settings.json");
        let mut s = Settings::default();
        assert!(!s.sync_repeat(crate::Repeat::Off), "already off");
        assert!(s.sync_repeat(crate::Repeat::One));
        assert!(!s.sync_repeat(crate::Repeat::One), "no second save");
        s.save(&path).unwrap();
        let back = Settings::load(&path);
        assert_eq!(crate::Repeat::parse(&back.repeat), crate::Repeat::One);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usable_dir_creates_and_accepts_writable_folder() {
        let base = scratch("ok");
        let songs = base.join(APP_SONGS_DIR);
        assert_eq!(usable_dir(&songs), Some(songs.clone()));
        assert!(songs.is_dir());
        // The write test leaves nothing behind.
        assert_eq!(std::fs::read_dir(&songs).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn usable_dir_rejects_folder_that_cannot_be_made() {
        let base = scratch("bad");
        let file = base.join("not-a-folder");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(usable_dir(&file.join(APP_SONGS_DIR)), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_setting_uses_default() {
        let s = Settings::default();
        assert_eq!(s.download_dir_or(Path::new("d")), PathBuf::from("d"));
        let s = Settings { download_dir: " e ".into(), ..Settings::default() };
        assert_eq!(s.download_dir_or(Path::new("d")), PathBuf::from("e"));
    }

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
