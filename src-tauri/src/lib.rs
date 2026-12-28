//! Rusty Record desktop shell: wires the `rr-core` engine to Tauri windows,
//! the system tray, media keys and (on Windows) the system media overlay.
//!
//! RAM strategy: the audio engine lives in a plain Rust thread. Minimizing or
//! closing the window *destroys* the webview (not just hides it), so while
//! music plays in the background only the Rust process + tray icon remain.

mod commands;
#[cfg(target_os = "android")]
mod mobile;
#[cfg(windows)]
mod smtc;
mod state;
mod ui;
#[cfg(desktop)]
mod updater;

use rr_core::{Db, Player, Repeat, Session, SessionSaver, Settings};
use state::{AppState, Paths};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{Manager, RunEvent};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    #[cfg(desktop)]
    {
        // Must be the first plugin: a second launch just re-opens the window.
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| ui::open_main(app)));
        builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    }

    #[cfg(target_os = "android")]
    {
        builder = builder.plugin(mobile::init());
    }

    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let paths = Paths::resolve(&handle)?;
            std::fs::create_dir_all(&paths.data)?;
            let settings = Settings::load(&paths.settings);
            let db = Db::open(&paths.data.join("library.db")).map_err(|e| e.to_string())?;

            // Allow the webview to show cover art from folders we know about.
            let music_dir = settings.download_dir_or(&paths.default_music);
            ui::allow_dir(&handle, &music_dir);
            // The queue, song and spot from last time (see rr_core::session).
            let saved = Session::load(&paths.session);
            let mut last_time = None;
            if let Ok(songs) = db.songs(None) {
                if let Some(s) = &saved {
                    let by_id: HashMap<i64, &rr_core::Song> = songs.iter().map(|s| (s.id, s)).collect();
                    last_time = s.restore(|id| by_id.get(&id).map(|s| (*s).clone()));
                }
                let mut seen = std::collections::HashSet::new();
                for s in songs {
                    if let Some(parent) = s.thumb.as_deref().and_then(|t| std::path::Path::new(t).parent()) {
                        if seen.insert(parent.to_path_buf()) {
                            ui::allow_dir(&handle, parent);
                        }
                    }
                }
            }

            let session = Arc::new(SessionSaver::new(paths.session.clone(), saved));
            let saver = session.clone();
            let ui_handle = handle.clone();
            let player = Player::spawn(
                settings.volume,
                settings.shuffle,
                Repeat::parse(&settings.repeat),
                move |st| {
                    saver.on_change(st);
                    ui::on_player_change(&ui_handle, st);
                },
            );
            player.send(rr_core::player::Cmd::Crossfade(settings.crossfade_secs as f32));

            #[cfg(target_os = "android")]
            mobile::set_player(player.clone());

            app.manage(AppState::new(db, player.clone(), session, settings.clone(), paths));

            #[cfg(desktop)]
            {
                ui::setup_tray(&handle)?;
                ui::setup_media_keys(&handle, settings.media_keys)?;
                updater::spawn_background_checks(&handle);
            }
            // After the media overlay has started, so it shows the song too.
            // It stays paused until the user presses play.
            if let Some(r) = last_time {
                player.send(rr_core::player::Cmd::Restore(r));
            }
            ui::open_main(&handle);
            Ok(())
        })
        .on_window_event(ui::on_window_event)
        .invoke_handler(tauri::generate_handler![
            commands::get_songs,
            commands::get_playlists,
            commands::get_playlist_songs,
            commands::create_playlist,
            commands::rename_playlist,
            commands::delete_playlist,
            commands::add_to_playlist,
            commands::remove_from_playlist,
            commands::reorder_playlist,
            commands::update_song,
            commands::delete_songs,
            commands::play_songs,
            commands::play_next,
            commands::enqueue,
            commands::player_cmd,
            commands::get_player_state,
            commands::start_download,
            commands::cancel_download,
            commands::get_downloads,
            commands::get_settings,
            commands::save_settings,
            commands::get_info,
            commands::import_folder,
            commands::update_downloader,
            commands::check_for_updates,
            commands::reinstall_downloader,
            commands::open_folder,
            commands::toggle_mini,
            commands::open_main_window,
            commands::take_shared_link,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Rusty Record")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                // Quitting mid-download must not leave yt-dlp or Deno running.
                let st = app.state::<AppState>();
                st.cancel_all_downloads();
                st.session.save_now(&st.player.state());
            }
            if let RunEvent::ExitRequested { code, api, .. } = event {
                // `code == None` means "the last window closed", not "Quit".
                if code.is_none() {
                    let st = app.state::<AppState>();
                    let hiding = st.hiding_to_tray.swap(false, Ordering::SeqCst);
                    let close_to_tray = st.settings.lock().map(|s| s.close_to_tray).unwrap_or(true);
                    if hiding || close_to_tray {
                        api.prevent_exit();
                    }
                }
            }
        });
}
