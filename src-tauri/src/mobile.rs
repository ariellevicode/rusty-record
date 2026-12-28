//! Android glue. The Kotlin side lives in
//! `gen/android/app/src/main/java/com/rustyrecord/app/`:
//!
//! - `RrPlugin.kt` finds YouTube audio streams (NewPipe Extractor), shows the
//!   media notification and receives links shared from other apps.
//! - `PlaybackService.kt` keeps playback alive in the background.
//! - `RrNative.kt` calls back into [`Java_com_rustyrecord_app_RrNative_action`]
//!   for notification / headset / lock-screen buttons.

use crate::ui;
use anyhow::{anyhow, Result};
use rr_core::direct::{Listing, Resolver, Stream};
use rr_core::player::Cmd;
use rr_core::{Player, PlayerState, Repeat};
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use tauri::plugin::mobile::PluginInvokeError;
use tauri::plugin::{Builder, PluginHandle, TauriPlugin};
use tauri::{AppHandle, Manager, Wry};

pub struct Mobile(PluginHandle<Wry>);

static PLAYER: OnceLock<Player> = OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();
static NOTIFY: OnceLock<Mutex<Sender<NowPlaying>>> = OnceLock::new();

pub fn init() -> TauriPlugin<Wry> {
    Builder::new("rusty-record")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.rustyrecord.app", "RrPlugin")?;
            let _ = APP.set(app.clone());

            // Notification updates go through one worker thread so the audio
            // thread never waits on Android's main thread.
            let (tx, rx) = mpsc::channel::<NowPlaying>();
            let worker = handle.clone();
            std::thread::Builder::new().name("rr-notify".into()).spawn(move || {
                for np in rx {
                    let _ = worker.run_mobile_plugin::<serde_json::Value>("playback", np);
                }
            })?;
            let _ = NOTIFY.set(Mutex::new(tx));
            app.manage(Mobile(handle));
            Ok(())
        })
        .build()
}

pub fn set_player(player: Player) {
    let _ = PLAYER.set(player);
}

fn plugin_err(e: PluginInvokeError) -> anyhow::Error {
    match e {
        PluginInvokeError::InvokeRejected(r) => anyhow!(r.message.unwrap_or_else(|| "unknown error".into())),
        other => anyhow!("{other}"),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListArgs<'a> {
    url: &'a str,
    playlist: bool,
    limit: Option<u32>,
    job: u64,
}

#[derive(Serialize)]
struct StreamArgs<'a> {
    url: &'a str,
}

impl Mobile {
    /// The app's Cancel while a link is still being looked up: stops the
    /// calls to YouTube, so the download ends now instead of after them.
    pub fn cancel_lookup(&self, job: u64) {
        let _ = self.0.run_mobile_plugin::<serde_json::Value>("cancelList", serde_json::json!({ "job": job }));
    }
}

impl Resolver for Mobile {
    fn list(&self, url: &str, playlist: bool, limit: Option<u32>, job: u64) -> Result<Listing> {
        self.0.run_mobile_plugin("list", ListArgs { url, playlist, limit, job }).map_err(plugin_err)
    }
    fn stream(&self, url: &str) -> Result<Stream> {
        self.0.run_mobile_plugin("stream", StreamArgs { url }).map_err(plugin_err)
    }
}

#[derive(Deserialize, Default)]
struct Shared {
    url: Option<String>,
}

/// The link most recently shared to the app ("Share → Rusty Record"), once.
pub fn take_shared_link(app: &AppHandle) -> Option<String> {
    let m = app.try_state::<Mobile>()?;
    m.0.run_mobile_plugin::<Shared>("takeSharedLink", serde_json::json!({})).ok().and_then(|s| s.url)
}

#[derive(Serialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
struct NowPlaying {
    active: bool,
    playing: bool,
    title: String,
    artist: String,
    cover: Option<String>,
    position: f64,
    duration: f64,
    /// 0 off, 1 repeat all, 2 repeat one (loop the current song).
    repeat: i64,
}

/// Last thing sent to the notification, and when.
static LAST: Mutex<Option<(NowPlaying, std::time::Instant)>> = Mutex::new(None);

/// Called on every player state change (~4×/s while playing). Only tells
/// Android when something visible changed: the song, play/pause, or a seek.
pub fn on_player_change(st: &PlayerState) {
    let Some(tx) = NOTIFY.get() else { return };
    let np = NowPlaying {
        active: st.current.is_some(),
        playing: st.playing,
        title: st.current.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
        artist: st.current.as_ref().map(|s| s.artist.clone()).unwrap_or_default(),
        cover: st.current.as_ref().and_then(|s| s.thumb.clone()),
        position: st.position,
        duration: st.duration,
        repeat: st.repeat.index(),
    };
    let mut last = LAST.lock().unwrap();
    let send = match last.as_ref() {
        None => true,
        Some((prev, at)) => {
            let same = prev.active == np.active
                && prev.playing == np.playing
                && prev.title == np.title
                && prev.cover == np.cover
                && prev.repeat == np.repeat
                && (prev.duration - np.duration).abs() < 0.5;
            // While playing, Android moves the seek bar by itself; only a seek
            // makes the position jump away from where it expects.
            let expected = if prev.playing { prev.position + at.elapsed().as_secs_f64() } else { prev.position };
            !same || (np.position - expected).abs() > 2.0
        }
    };
    if send {
        *last = Some((np.clone(), std::time::Instant::now()));
        let _ = tx.lock().unwrap().send(np);
    }
}

/// Buttons on the notification, lock screen, headset or a Bluetooth device.
/// Codes match `RrNative.kt`.
#[no_mangle]
pub extern "system" fn Java_com_rustyrecord_app_RrNative_action(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    code: i32,
    value: f64,
) {
    if code == 7 {
        if let Some(app) = APP.get() {
            ui::emit_ui(app, "shared-link", ());
        }
        return;
    }
    let Some(p) = PLAYER.get() else { return };
    let cmd = match code {
        1 => Cmd::Play,
        2 => Cmd::Pause,
        3 => Cmd::Toggle,
        4 => Cmd::Next,
        5 => Cmd::Prev,
        6 => Cmd::Seek(value),
        // The repeat button on the notification (-1 = next mode), or a mode
        // set by a Bluetooth device / Android Auto. Saved by ui::on_player_change.
        8 if value < 0.0 => Cmd::Repeat(p.state().repeat.cycle()),
        8 => Cmd::Repeat(Repeat::from_index(value as i64)),
        _ => return,
    };
    p.send(cmd);
}
