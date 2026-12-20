//! Windows, tray icon and media keys (see `smtc` for the Windows media overlay).

use crate::state::AppState;
#[cfg(desktop)]
use rr_core::player::Cmd;
use rr_core::PlayerState;
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, Window, WindowEvent};

/// Emit only when a window exists — no webview, no work.
pub fn emit_ui<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    if !app.webview_windows().is_empty() {
        let _ = app.emit(event, payload);
    }
}

pub fn allow_dir(app: &AppHandle, dir: &Path) {
    let _ = app.asset_protocol_scope().allow_directory(dir, true);
}

static LAST_SONG: AtomicI64 = AtomicI64::new(-1);

pub fn on_player_change(app: &AppHandle, st: &PlayerState) {
    // Tray tooltip shows the current song (cheap, only on change).
    let id = st.current.as_ref().map(|s| s.id).unwrap_or(0);
    if LAST_SONG.swap(id, Ordering::Relaxed) != id {
        #[cfg(desktop)]
        if let Some(tray) = app.tray_by_id("main") {
            let tip = match &st.current {
                Some(s) if s.artist.is_empty() => format!("Rusty Record — {}", s.title),
                Some(s) => format!("Rusty Record — {} · {}", s.title, s.artist),
                None => "Rusty Record".into(),
            };
            // Windows limits tooltips to 127 chars.
            let tip: String = tip.chars().take(120).collect();
            let _ = tray.set_tooltip(Some(tip));
        }
    }
    // Remember the repeat mode however it was changed (the Windows media
    // overlay and Android's media controls talk to the player directly).
    if let Some(state) = app.try_state::<AppState>() {
        let changed = state.settings.lock().map(|mut s| s.sync_repeat(st.repeat)).unwrap_or(false);
        if changed {
            state.save_settings();
        }
    }
    #[cfg(target_os = "android")]
    crate::mobile::on_player_change(st);
    #[cfg(windows)]
    crate::smtc::on_player_change(st);
    emit_ui(app, "player-state", st.clone());
}

pub fn open_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        #[cfg(desktop)]
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()));
    // Phones have one full-screen window; sizes only matter on desktop.
    #[cfg(desktop)]
    let builder = builder.title("Rusty Record").inner_size(1100.0, 700.0).min_inner_size(760.0, 500.0).center();
    let _ = builder.build();
}

#[cfg(desktop)]
pub fn toggle_mini(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("mini") {
        let _ = w.destroy();
        return;
    }
    let on_top = app.state::<AppState>().settings.lock().map(|s| s.mini_on_top).unwrap_or(true);
    let _ = WebviewWindowBuilder::new(app, "mini", WebviewUrl::App("index.html#mini".into()))
        .title("Rusty Record — mini")
        .inner_size(380.0, 96.0)
        .resizable(false)
        .decorations(false)
        .always_on_top(on_top)
        .skip_taskbar(true)
        .build();
}

pub fn set_mini_on_top(app: &AppHandle, on: bool) {
    #[cfg(desktop)]
    if let Some(w) = app.get_webview_window("mini") {
        let _ = w.set_always_on_top(on);
    }
    #[cfg(not(desktop))]
    let _ = (app, on);
}

/// No mini player on phones.
#[cfg(not(desktop))]
pub fn toggle_mini(_app: &AppHandle) {}

/// Minimize → tray: destroy the main webview to give its RAM back.
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != "main" {
        return;
    }
    if let WindowEvent::Resized(_) = event {
        let app = window.app_handle();
        let st = app.state::<AppState>();
        let to_tray = st.settings.lock().map(|s| s.minimize_to_tray).unwrap_or(true);
        if to_tray && window.is_minimized().unwrap_or(false) {
            st.hiding_to_tray.store(true, Ordering::SeqCst);
            let w = window.clone();
            // Destroy outside of the event callback.
            std::thread::spawn(move || {
                let _ = w.destroy();
            });
        }
    }
}

#[cfg(desktop)]
pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let toggle = MenuItem::with_id(app, "toggle", "Play / Pause", true, None::<&str>)?;
    let next = MenuItem::with_id(app, "next", "Next", true, None::<&str>)?;
    let prev = MenuItem::with_id(app, "prev", "Previous", true, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", "Open Rusty Record", true, None::<&str>)?;
    let mini = MenuItem::with_id(app, "mini", "Mini player", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &toggle,
            &next,
            &prev,
            &PredefinedMenuItem::separator(app)?,
            &show,
            &mini,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;

    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Rusty Record")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| {
            let st = app.state::<AppState>();
            match e.id.as_ref() {
                "toggle" => st.player.send(Cmd::Toggle),
                "next" => st.player.send(Cmd::Next),
                "prev" => st.player.send(Cmd::Prev),
                "show" => open_main(app),
                "mini" => toggle_mini(app),
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                open_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

/// Media keys. On Windows the system media overlay (SMTC) handles them: it
/// also shows the song in the volume flyout / lock screen, and Windows hands
/// the keys to whichever app played last instead of us grabbing them for
/// good. Global shortcuts are the fallback (other OSes, or if SMTC fails).
#[cfg(desktop)]
pub fn setup_media_keys(app: &AppHandle, enabled: bool) -> tauri::Result<()> {
    use tauri_plugin_global_shortcut::{Code, Modifiers, ShortcutState};
    #[cfg(windows)]
    if crate::smtc::start(app.state::<AppState>().player.clone(), enabled) {
        return Ok(());
    }
    app.plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(|app, sc, ev| {
                if ev.state() != ShortcutState::Pressed {
                    return;
                }
                let st = app.state::<AppState>();
                let none = Modifiers::empty();
                if sc.matches(none, Code::MediaPlayPause) {
                    st.player.send(Cmd::Toggle);
                } else if sc.matches(none, Code::MediaTrackNext) {
                    st.player.send(Cmd::Next);
                } else if sc.matches(none, Code::MediaTrackPrevious) {
                    st.player.send(Cmd::Prev);
                } else if sc.matches(none, Code::MediaStop) {
                    st.player.send(Cmd::Pause);
                }
            })
            .build(),
    )?;
    set_media_keys(app, enabled);
    Ok(())
}

#[cfg(desktop)]
pub fn set_media_keys(app: &AppHandle, enabled: bool) {
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut};
    #[cfg(windows)]
    if crate::smtc::is_running() {
        crate::smtc::set_enabled(enabled);
        return;
    }
    let gs = app.global_shortcut();
    let keys = [Code::MediaPlayPause, Code::MediaTrackNext, Code::MediaTrackPrevious, Code::MediaStop];
    for k in keys {
        let sc = Shortcut::new(None, k);
        if enabled {
            if !gs.is_registered(sc) {
                // Another app may own the key; that's fine.
                let _ = gs.register(sc);
            }
        } else {
            let _ = gs.unregister(sc);
        }
    }
}

#[cfg(not(desktop))]
pub fn set_media_keys(_app: &AppHandle, _enabled: bool) {}
