use rr_core::downloader::{CancelHandle, DlEvent};
use rr_core::{Db, Player, SessionSaver, Settings};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager};

pub struct Paths {
    pub data: PathBuf,
    pub bin: PathBuf,
    pub settings: PathBuf,
    /// The queue, song and spot to pick up from next time.
    pub session: PathBuf,
    pub default_music: PathBuf,
}

impl Paths {
    pub fn resolve(app: &AppHandle) -> Result<Paths, Box<dyn std::error::Error>> {
        let data = app.path().app_data_dir()?;
        let default_music = songs_next_to_app().unwrap_or_else(|| {
            app.path()
                .audio_dir()
                .map(|d| d.join("Rusty Record"))
                .unwrap_or_else(|_| data.join("music"))
        });
        Ok(Paths { bin: data.join("bin"), settings: data.join("settings.json"), session: data.join("session.json"), data, default_music })
    }
}

/// Default download folder on Windows: a "Songs" folder inside the app's install
/// folder (per-user install: %LOCALAPPDATA%\Rusty Record\Songs). The NSIS
/// uninstaller only deletes the files it installed and removes the install folder
/// only if it is empty, so songs here survive uninstalls, reinstalls and updates.
/// Falls back to Music\Rusty Record when the folder isn't writable (e.g. the
/// MSI's per-machine install under Program Files). Debug builds keep the old
/// default so `tauri dev` doesn't put songs inside `target/`.
#[cfg(all(windows, not(debug_assertions)))]
fn songs_next_to_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    rr_core::settings::usable_dir(&exe.parent()?.join(rr_core::settings::APP_SONGS_DIR))
}

#[cfg(not(all(windows, not(debug_assertions))))]
fn songs_next_to_app() -> Option<PathBuf> {
    None
}

/// A running download. Kept here (not only in the UI) because minimizing
/// destroys the window: when it opens again, it asks for these so the
/// download still shows and can be cancelled.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub job: u64,
    pub url: String,
    /// Songs finished so far.
    pub ok: u32,
    /// Latest status or progress, for the UI to show.
    pub last: Option<DlEvent>,
    #[serde(skip)]
    pub cancel: CancelHandle,
}

pub struct AppState {
    pub db: Mutex<Db>,
    pub player: Player,
    pub session: Arc<SessionSaver>,
    pub settings: Mutex<Settings>,
    pub paths: Paths,
    /// Running downloads.
    pub jobs: Mutex<HashMap<u64, Job>>,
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
    pub fn new(db: Db, player: Player, session: Arc<SessionSaver>, settings: Settings, paths: Paths) -> Self {
        AppState {
            db: Mutex::new(db),
            player,
            session,
            settings: Mutex::new(settings),
            paths,
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(1),
            tools_lock: Mutex::new(()),
            ytdlp_running: AtomicUsize::new(0),
            hiding_to_tray: AtomicBool::new(false),
        }
    }

    /// Remember what a running download last reported.
    pub fn note_download(&self, job: u64, ev: &DlEvent) {
        if let Some(j) = self.jobs.lock().unwrap().get_mut(&job) {
            match ev {
                DlEvent::Status { .. } | DlEvent::Progress { .. } => j.last = Some(ev.clone()),
                DlEvent::Item { .. } => j.ok += 1,
                DlEvent::Done { .. } | DlEvent::Log { .. } => {}
            }
        }
    }

    /// Stop every download, with the yt-dlp and Deno processes behind it.
    pub fn cancel_all_downloads(&self) {
        for j in self.jobs.lock().unwrap().values() {
            j.cancel.cancel();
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
