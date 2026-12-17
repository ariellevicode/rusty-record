//! Self-updates from the GitHub releases (`latest.json`), desktop only.
//!
//! RAM strategy: no webview and no timers. One plain thread sleeps between
//! checks (a parked thread costs almost nothing), and the HTTP client only
//! exists for the second or two a check takes. The "install?" question is a
//! native dialog, so it works even while the window is closed to the tray.

use crate::state::AppState;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::UpdaterExt;

/// Let startup (library, tray, audio) settle before touching the network.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(90);
/// After that, look again once a day for people who never quit the app.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Only one check / install at a time (background + "Check now" button).
static BUSY: AtomicBool = AtomicBool::new(false);
/// A version the user said "Later" to: don't ask again until the app restarts.
static DECLINED: Mutex<Option<String>> = Mutex::new(None);

fn auto_update_on(app: &AppHandle) -> bool {
    app.state::<AppState>().settings.lock().map(|s| s.auto_update).unwrap_or(true)
}

/// Starts the background checker. The thread stays asleep the whole time
/// and re-reads the setting before every check, so turning the switch off
/// in Settings takes effect without a restart.
pub fn spawn_background_checks(app: &AppHandle) {
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("update-check".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            std::thread::sleep(FIRST_CHECK_DELAY);
            loop {
                if auto_update_on(&app) {
                    if let Err(err) = tauri::async_runtime::block_on(check_and_prompt(&app, false)) {
                        eprintln!("update check failed: {err}");
                    }
                }
                std::thread::sleep(CHECK_EVERY);
            }
        });
}

/// Checks once. If there is a newer version, asks with a native dialog and
/// installs it on "yes" (on Windows the installer takes over and the app exits).
/// Returns a short message for the Settings page.
pub async fn check_and_prompt(app: &AppHandle, manual: bool) -> Result<String, String> {
    if BUSY.swap(true, Ordering::SeqCst) {
        return Ok("Already checking for updates.".into());
    }
    let result = run_check(app, manual).await;
    BUSY.store(false, Ordering::SeqCst);
    result
}

async fn run_check(app: &AppHandle, manual: bool) -> Result<String, String> {
    let updater = app
        .updater_builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let update = updater.check().await.map_err(|e| e.to_string())?;
    drop(updater);

    let Some(update) = update else {
        return Ok("You're on the latest version.".into());
    };

    let version = update.version.clone();
    let declined = DECLINED.lock().map(|d| d.as_deref() == Some(version.as_str())).unwrap_or(false);
    if !manual && declined {
        return Ok(format!("Version {version} is available."));
    }

    let notes = update
        .body
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(|b| {
            let short: String = b.chars().take(600).collect();
            if short.len() < b.len() { format!("\n\n{short}…") } else { format!("\n\n{short}") }
        })
        .unwrap_or_default();

    let mut dialog = app
        .dialog()
        .message(format!(
            "Rusty Record {version} is available (you have {}).\n\n\
             Installing closes the app for a few seconds and opens it again.{notes}",
            update.current_version
        ))
        .title("Update available")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom("Install and restart".into(), "Later".into()));
    if let Some(main) = app.get_webview_window("main") {
        dialog = dialog.parent(&main);
    }
    // The native dialog blocks its thread until answered, so keep it off the async workers.
    let install = tauri::async_runtime::spawn_blocking(move || dialog.blocking_show())
        .await
        .unwrap_or(false);

    if !install {
        if let Ok(mut d) = DECLINED.lock() {
            *d = Some(version.clone());
        }
        return Ok(format!("Version {version} is available. You chose to install it later."));
    }

    // The signature is checked before anything is installed. On Windows this
    // launches the installer and exits the app; it restarts when it's done.
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| format!("Couldn't install the update: {e}"))?;
    app.restart();
}
