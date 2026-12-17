use rr_core::downloader::CancelHandle;
use rr_core::{Db, Player, Settings};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

pub struct Paths {
    pub data: PathBuf,
    pub bin: PathBuf,
    pub settings: PathBuf,
    pub default_music: PathBuf,
}

impl Paths {
    pub fn resolve(app: &AppHandle) -> Result<Paths, Box<dyn std::error::Error>> {
        let data = app.path().app_data_dir()?;
        let default_music = app
            .path()
            .audio_dir()
            .map(|d| d.join("Rusty Record"))
            .unwrap_or_else(|_| data.join("music"));
        Ok(Paths { bin: data.join("bin"), settings: data.join("settings.json"), data, default_music })
    }
}

pub struct AppState {
    pub db: Mutex<Db>,
    pub player: Player,
    pub settings: Mutex<Settings>,
    pub paths: Paths,
    pub jobs: Mutex<HashMap<u64, CancelHandle>>,
    pub next_job: AtomicU64,
    /// Serializes first-run tool downloads and yt-dlp updates.
    pub tools_lock: Mutex<()>,
    /// How many downloads are running yt-dlp right now. Changed only while
    /// holding `tools_lock`, so an update never replaces a running yt-dlp.
    pub ytdlp_running: AtomicUsize,
    /// Set right before we destroy the main window on minimize, so the
    /// resulting "last window closed" doesn't quit the app.
    pub hiding_to_tray: AtomicBool,
}

impl AppState {
    pub fn new(db: Db, player: Player, settings: Settings, paths: Paths) -> Self {
        AppState {
            db: Mutex::new(db),
            player,
            settings: Mutex::new(settings),
            paths,
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(1),
            tools_lock: Mutex::new(()),
            ytdlp_running: AtomicUsize::new(0),
            hiding_to_tray: AtomicBool::new(false),
        }
    }

    pub fn music_dir(&self) -> PathBuf {
        self.settings.lock().unwrap().download_dir_or(&self.paths.default_music)
    }

    pub fn save_settings(&self) {
        let s = self.settings.lock().unwrap().clone();
        if let Err(e) = s.save(&self.paths.settings) {
            eprintln!("saving settings failed: {e:#}");
        }
    }
}
