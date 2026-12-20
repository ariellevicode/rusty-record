//! Windows System Media Transport Controls (SMTC): the media overlay that
//! shows up next to the volume flyout, in the quick settings panel and on the
//! lock screen.
//!
//! It lives on its own small thread with a hidden, never-shown window, so it
//! keeps working when the main webview has been destroyed (minimized / closed
//! to tray). Windows also routes the keyboard's media keys to the active SMTC
//! session, so on Windows this replaces the global-shortcut media keys and
//! plays nicely with other media apps instead of grabbing the keys for good.
//!
//! Cost: one idle thread blocked in `GetMessageW` and one hidden window.
//! Updates are sent only when the song, play/pause state or repeat mode
//! actually changes.
//!
//! The repeat mode (off / repeat all / repeat one) is shown as the overlay's
//! auto-repeat mode, and Windows or other media apps that offer a repeat
//! button can change it from there.

use rr_core::player::Cmd;
use rr_core::{Player, PlayerState, Repeat};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;

use windows::core::{h, HSTRING, PCWSTR};
use windows::Foundation::TypedEventHandler;
use windows::Media::{
    AutoRepeatModeChangeRequestedEventArgs, MediaPlaybackAutoRepeatMode, MediaPlaybackStatus, MediaPlaybackType,
    SystemMediaTransportControls, SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
};
use windows::Storage::StorageFile;
use windows::Storage::Streams::RandomAccessStreamReference;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::{ISystemMediaTransportControlsInterop, RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PostMessageW, RegisterClassW, TranslateMessage, MSG,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WNDCLASSW,
};

/// Posted to the hidden window to say "there's something in the channel".
const WM_RR_UPDATE: u32 = WM_APP + 1;

enum Msg {
    /// `None` = nothing loaded.
    Track(Option<Track>),
    Playing(bool),
    Repeat(Repeat),
    Enabled(bool),
}

struct Track {
    title: String,
    artist: String,
    thumb: Option<String>,
}

struct Handle {
    tx: Sender<Msg>,
    /// The hidden window, as an integer so it can be shared across threads.
    hwnd: usize,
}

static SMTC: OnceLock<Handle> = OnceLock::new();
/// Hash of the last (song, title, artist, cover) we pushed, to skip repeats.
static LAST_TRACK: AtomicU64 = AtomicU64::new(0);
/// 0 = unknown, 1 = paused, 2 = playing.
static LAST_PLAYING: AtomicU64 = AtomicU64::new(0);
/// 0 = unknown, else `Repeat::index() + 1`.
static LAST_REPEAT: AtomicU64 = AtomicU64::new(0);

/// Our repeat modes as Windows names them: repeat one = "Track".
fn repeat_mode(r: Repeat) -> MediaPlaybackAutoRepeatMode {
    match r {
        Repeat::Off => MediaPlaybackAutoRepeatMode::None,
        Repeat::All => MediaPlaybackAutoRepeatMode::List,
        Repeat::One => MediaPlaybackAutoRepeatMode::Track,
    }
}

fn repeat_from_mode(m: MediaPlaybackAutoRepeatMode) -> Repeat {
    match m {
        MediaPlaybackAutoRepeatMode::List => Repeat::All,
        MediaPlaybackAutoRepeatMode::Track => Repeat::One,
        _ => Repeat::Off,
    }
}

/// Start the media controls. Returns `false` if Windows refused (very old
/// Windows, or an N edition without media features), so the caller can fall
/// back to global-shortcut media keys.
pub fn start(player: Player, enabled: bool) -> bool {
    if SMTC.get().is_some() {
        return true;
    }
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(usize, Sender<Msg>), String>>();
    let spawned = std::thread::Builder::new()
        .name("rr-smtc".into())
        // The thread only shuttles small messages; keep its stack small.
        .stack_size(256 * 1024)
        .spawn(move || {
            let (tx, rx) = mpsc::channel::<Msg>();
            match init(&player, enabled) {
                Ok((hwnd, smtc)) => {
                    let _ = ready_tx.send(Ok((hwnd.0 as usize, tx)));
                    run(hwnd, &smtc, rx);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                }
            }
        });
    if spawned.is_err() {
        return false;
    }
    match ready_rx.recv() {
        Ok(Ok((hwnd, tx))) => {
            let _ = SMTC.set(Handle { tx, hwnd });
            true
        }
        Ok(Err(e)) => {
            eprintln!("Windows media controls unavailable: {e}");
            false
        }
        Err(_) => false,
    }
}

pub fn is_running() -> bool {
    SMTC.get().is_some()
}

/// Turn the overlay (and media-key handling) on or off.
pub fn set_enabled(enabled: bool) {
    send(Msg::Enabled(enabled));
}

/// Called from the audio thread on every state snapshot (~4×/s while
/// playing). Cheap: it only hashes a few strings and sends when something
/// the overlay shows has changed.
pub fn on_player_change(st: &PlayerState) {
    if SMTC.get().is_none() {
        return;
    }
    let key = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match &st.current {
            Some(s) => (s.id, &s.title, &s.artist, &s.thumb).hash(&mut h),
            None => 0u8.hash(&mut h),
        }
        // Never 0, so the first song always goes through.
        h.finish() | 1
    };
    if LAST_TRACK.swap(key, Ordering::Relaxed) != key {
        send(Msg::Track(st.current.as_ref().map(|s| Track {
            title: s.title.clone(),
            artist: s.artist.clone(),
            thumb: s.thumb.clone(),
        })));
        // A new track resets the status on our side; re-send it below.
        LAST_PLAYING.store(0, Ordering::Relaxed);
    }
    let repeat = st.repeat.index() as u64 + 1;
    if LAST_REPEAT.swap(repeat, Ordering::Relaxed) != repeat {
        send(Msg::Repeat(st.repeat));
    }
    if st.current.is_none() {
        return; // The overlay was closed above; no status to show.
    }
    let playing = if st.playing { 2 } else { 1 };
    if LAST_PLAYING.swap(playing, Ordering::Relaxed) != playing {
        send(Msg::Playing(st.playing));
    }
}

fn send(msg: Msg) {
    if let Some(h) = SMTC.get() {
        if h.tx.send(msg).is_ok() {
            unsafe {
                let _ = PostMessageW(Some(HWND(h.hwnd as *mut _)), WM_RR_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn init(player: &Player, enabled: bool) -> windows::core::Result<(HWND, SystemMediaTransportControls)> {
    unsafe {
        // Fine if COM is already initialized on this thread.
        let _ = RoInitialize(RO_INIT_MULTITHREADED);

        let instance = GetModuleHandleW(None)?;
        let class = h!("RustyRecordMediaWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: instance.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // A top-level window that is never shown. SMTC needs a real
        // top-level window (message-only windows are rejected).
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            h!("Rusty Record"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        let interop = windows::core::factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        let smtc: SystemMediaTransportControls = interop.GetForWindow(hwnd)?;
        smtc.SetIsPlayEnabled(true)?;
        smtc.SetIsPauseEnabled(true)?;
        smtc.SetIsNextEnabled(true)?;
        smtc.SetIsPreviousEnabled(true)?;
        smtc.SetIsStopEnabled(true)?;
        smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
        smtc.SetIsEnabled(enabled)?;

        let repeat_player = player.clone();
        let player = player.clone();
        smtc.ButtonPressed(&TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            let button = args.ok()?.Button()?;
            let cmd = match button {
                SystemMediaTransportControlsButton::Play => Cmd::Play,
                SystemMediaTransportControlsButton::Pause => Cmd::Pause,
                SystemMediaTransportControlsButton::Next => Cmd::Next,
                SystemMediaTransportControlsButton::Previous => Cmd::Prev,
                SystemMediaTransportControlsButton::Stop => Cmd::Pause,
                _ => return Ok(()),
            };
            player.send(cmd);
            Ok(())
        }))?;

        // A repeat button outside the app (Windows or a media-control app).
        // The player's next state snapshot sets the overlay's mode back.
        smtc.AutoRepeatModeChangeRequested(&TypedEventHandler::<
            SystemMediaTransportControls,
            AutoRepeatModeChangeRequestedEventArgs,
        >::new(move |_, args| {
            let mode = args.ok()?.RequestedAutoRepeatMode()?;
            repeat_player.send(Cmd::Repeat(repeat_from_mode(mode)));
            Ok(())
        }))?;

        Ok((hwnd, smtc))
    }
}

fn run(hwnd: HWND, smtc: &SystemMediaTransportControls, rx: Receiver<Msg>) {
    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break; // WM_QUIT or error
        }
        if msg.hwnd == hwnd && msg.message == WM_RR_UPDATE {
            while let Ok(m) = rx.try_recv() {
                if let Err(e) = apply(smtc, m) {
                    eprintln!("media controls update failed: {e}");
                }
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn apply(smtc: &SystemMediaTransportControls, m: Msg) -> windows::core::Result<()> {
    match m {
        Msg::Enabled(on) => smtc.SetIsEnabled(on)?,
        Msg::Repeat(r) => smtc.SetAutoRepeatMode(repeat_mode(r))?,
        Msg::Playing(playing) => smtc.SetPlaybackStatus(if playing {
            MediaPlaybackStatus::Playing
        } else {
            MediaPlaybackStatus::Paused
        })?,
        Msg::Track(track) => {
            let du = smtc.DisplayUpdater()?;
            du.ClearAll()?;
            match track {
                None => {
                    du.Update()?;
                    smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
                }
                Some(t) => {
                    du.SetType(MediaPlaybackType::Music)?;
                    let music = du.MusicProperties()?;
                    music.SetTitle(&HSTRING::from(t.title.as_str()))?;
                    if !t.artist.is_empty() {
                        music.SetArtist(&HSTRING::from(t.artist.as_str()))?;
                    }
                    if let Some(thumb) = t.thumb.filter(|p| std::path::Path::new(p).is_file()) {
                        // A missing or unreadable cover shouldn't hide the title.
                        match cover(&thumb) {
                            Ok(r) => du.SetThumbnail(&r)?,
                            Err(e) => eprintln!("media overlay: can't use cover {thumb}: {e}"),
                        }
                    }
                    du.Update()?;
                }
            }
        }
    }
    Ok(())
}

/// Hand Windows a reference to the cover file; it reads it lazily itself.
fn cover(path: &str) -> windows::core::Result<RandomAccessStreamReference> {
    // StorageFile only accepts backslashes; paths can come with forward ones
    // (e.g. a download folder typed as "D:/Music").
    let path = path.replace('/', "\\");
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path))?.join()?;
    RandomAccessStreamReference::CreateFromFile(&file)
}

#[cfg(test)]
mod tests {
    //! Run on the Windows CI machine (`cargo test -p rusty-record --lib smtc`):
    //! these talk to the real Windows media controls, not a mock.
    use super::*;
    use rr_core::{Repeat, Song};

    fn player() -> Player {
        Player::spawn(0.5, false, Repeat::Off, |_| {})
    }

    fn song(title: &str, artist: &str, thumb: Option<String>) -> Song {
        Song {
            id: 1,
            yt_id: None,
            title: title.into(),
            artist: artist.into(),
            duration: 0.0,
            path: String::new(),
            thumb,
            added_at: 0,
        }
    }

    #[test]
    fn overlay_shows_song_status_and_cover() -> windows::core::Result<()> {
        let (_hwnd, smtc) = init(&player(), true)?;
        assert!(smtc.IsEnabled()?);
        assert!(smtc.IsPlayEnabled()? && smtc.IsPauseEnabled()?);
        assert!(smtc.IsNextEnabled()? && smtc.IsPreviousEnabled()?);
        assert_eq!(smtc.PlaybackStatus()?, MediaPlaybackStatus::Closed);

        // Mixed slashes on purpose, as paths can arrive that way.
        let cover = concat!(env!("CARGO_MANIFEST_DIR"), "/icons/128x128.png").to_string();
        if let Err(e) = super::cover(&cover) {
            panic!("cover {cover} can't be read: {e}");
        }
        let s = song("Test Song ✓", "Test Artist", Some(cover));
        apply(&smtc, Msg::Track(Some(Track { title: s.title.clone(), artist: s.artist.clone(), thumb: s.thumb.clone() })))?;
        apply(&smtc, Msg::Playing(true))?;

        let du = smtc.DisplayUpdater()?;
        assert_eq!(du.Type()?, MediaPlaybackType::Music);
        assert_eq!(du.MusicProperties()?.Title()?.to_string(), "Test Song ✓");
        assert_eq!(du.MusicProperties()?.Artist()?.to_string(), "Test Artist");
        assert!(du.Thumbnail().is_ok(), "cover should be set");
        assert_eq!(smtc.PlaybackStatus()?, MediaPlaybackStatus::Playing);

        apply(&smtc, Msg::Playing(false))?;
        assert_eq!(smtc.PlaybackStatus()?, MediaPlaybackStatus::Paused);

        // A song without a cover (or with a missing file) still shows its title.
        apply(&smtc, Msg::Track(Some(Track { title: "No Cover".into(), artist: String::new(), thumb: Some("C:\\nope.webp".into()) })))?;
        assert_eq!(du.MusicProperties()?.Title()?.to_string(), "No Cover");
        assert!(du.Thumbnail().is_err(), "no cover after a song without one");

        // Queue emptied: overlay closes.
        apply(&smtc, Msg::Track(None))?;
        assert_eq!(smtc.PlaybackStatus()?, MediaPlaybackStatus::Closed);

        // Looping the current song shows as Windows' "repeat track" mode.
        apply(&smtc, Msg::Repeat(Repeat::One))?;
        assert_eq!(smtc.AutoRepeatMode()?, MediaPlaybackAutoRepeatMode::Track);
        apply(&smtc, Msg::Repeat(Repeat::All))?;
        assert_eq!(smtc.AutoRepeatMode()?, MediaPlaybackAutoRepeatMode::List);
        apply(&smtc, Msg::Repeat(Repeat::Off))?;
        assert_eq!(smtc.AutoRepeatMode()?, MediaPlaybackAutoRepeatMode::None);

        // The "Media keys" setting turns the overlay off and on.
        apply(&smtc, Msg::Enabled(false))?;
        assert!(!smtc.IsEnabled()?);
        apply(&smtc, Msg::Enabled(true))?;
        assert!(smtc.IsEnabled()?);
        Ok(())
    }

    #[test]
    fn repeat_modes_round_trip_through_windows_names() {
        for r in [Repeat::Off, Repeat::All, Repeat::One] {
            assert_eq!(repeat_from_mode(repeat_mode(r)), r);
        }
        assert_eq!(repeat_mode(Repeat::One), MediaPlaybackAutoRepeatMode::Track);
    }

    #[test]
    fn starts_in_background_and_accepts_updates() {
        assert!(start(player(), true), "media controls thread should start");
        assert!(is_running());
        let mut st = PlayerState::default();
        st.current = Some(song("Background", "Artist", None));
        st.playing = true;
        // Same snapshot twice: second one is deduplicated, neither may panic.
        on_player_change(&st);
        on_player_change(&st);
        st.playing = false;
        on_player_change(&st);
        st.repeat = Repeat::One;
        on_player_change(&st);
        st.current = None;
        on_player_change(&st);
        set_enabled(false);
        set_enabled(true);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
