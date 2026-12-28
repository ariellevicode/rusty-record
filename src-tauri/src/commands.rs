//! Commands callable from the UI (`invoke("name", {...})`).

use crate::state::{AppState, Job};
use crate::ui;
#[cfg(not(target_os = "android"))]
use rr_core::downloader;
use rr_core::downloader::{CancelHandle, DlEvent, Request};
use rr_core::player::Cmd;
#[cfg(not(target_os = "android"))]
use rr_core::tools::AutoUpdate;
use rr_core::tools::Tools;
use rr_core::{Playlist, PlayerState, Repeat, Settings, Song};
use serde::Serialize;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Manager, State};

type R<T> = Result<T, String>;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

// ---------------- library ----------------

#[tauri::command]
pub fn get_songs(st: State<AppState>, search: Option<String>) -> R<Vec<Song>> {
    st.db.lock().unwrap().songs(search.as_deref()).map_err(e)
}

#[tauri::command]
pub fn get_playlists(st: State<AppState>) -> R<Vec<Playlist>> {
    st.db.lock().unwrap().playlists().map_err(e)
}

#[tauri::command]
pub fn get_playlist_songs(st: State<AppState>, id: i64) -> R<Vec<Song>> {
    st.db.lock().unwrap().playlist_songs(id).map_err(e)
}

#[tauri::command]
pub fn create_playlist(st: State<AppState>, name: String, song_ids: Option<Vec<i64>>) -> R<i64> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the playlist a name".into());
    }
    let db = st.db.lock().unwrap();
    let id = db.create_playlist(name).map_err(e)?;
    if let Some(ids) = song_ids {
        db.add_to_playlist(id, &ids).map_err(e)?;
    }
    Ok(id)
}

#[tauri::command]
pub fn rename_playlist(st: State<AppState>, id: i64, name: String) -> R<()> {
    st.db.lock().unwrap().rename_playlist(id, name.trim()).map_err(e)
}

#[tauri::command]
pub fn delete_playlist(st: State<AppState>, id: i64) -> R<()> {
    st.db.lock().unwrap().delete_playlist(id).map_err(e)
}

#[tauri::command]
pub fn add_to_playlist(st: State<AppState>, playlist_id: i64, song_ids: Vec<i64>) -> R<usize> {
    st.db.lock().unwrap().add_to_playlist(playlist_id, &song_ids).map_err(e)
}

#[tauri::command]
pub fn remove_from_playlist(st: State<AppState>, playlist_id: i64, song_id: i64) -> R<()> {
    st.db.lock().unwrap().remove_from_playlist(playlist_id, song_id).map_err(e)
}

#[tauri::command]
pub fn reorder_playlist(st: State<AppState>, playlist_id: i64, song_ids: Vec<i64>) -> R<()> {
    st.db.lock().unwrap().reorder_playlist(playlist_id, &song_ids).map_err(e)
}

#[tauri::command]
pub fn update_song(st: State<AppState>, id: i64, title: String, artist: String) -> R<()> {
    st.db.lock().unwrap().update_song(id, title.trim(), artist.trim()).map_err(e)
}

/// Remove songs from the library; optionally delete the audio + cover files too.
#[tauri::command]
pub fn delete_songs(st: State<AppState>, ids: Vec<i64>, delete_files: bool) -> R<usize> {
    let db = st.db.lock().unwrap();
    let mut n = 0;
    for id in ids {
        if let Some(s) = db.delete_song(id).map_err(e)? {
            st.player.send(Cmd::Forget(id));
            if delete_files {
                let _ = std::fs::remove_file(&s.path);
                if let Some(t) = &s.thumb {
                    let _ = std::fs::remove_file(t);
                }
            }
            n += 1;
        }
    }
    Ok(n)
}

#[tauri::command]
pub fn import_folder(app: AppHandle, st: State<AppState>, path: String) -> R<usize> {
    let root = PathBuf::from(&path);
    if !root.is_dir() {
        return Err("That folder doesn't exist".into());
    }
    let mut files = Vec::new();
    walk(&root, 0, &mut files);
    let db = st.db.lock().unwrap();
    let mut added = 0;
    for f in files {
        let stem = f.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        // "Artist - Title" is the most common naming scheme.
        let (artist, title) = match stem.split_once(" - ") {
            Some((a, t)) => (a.trim().to_string(), t.trim().to_string()),
            None => (String::new(), stem.clone()),
        };
        if db.add_local_file(&f.to_string_lossy(), &title, &artist).map_err(e)?.is_some() {
            added += 1;
        }
    }
    drop(db);
    ui::emit_ui(&app, "library-changed", ());
    Ok(added)
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk(&p, depth + 1, out);
        } else if rr_core::util::is_audio(&p) {
            out.push(p);
        }
    }
}

// ---------------- playback ----------------

#[tauri::command]
pub fn play_songs(st: State<AppState>, ids: Vec<i64>, start: usize) -> R<()> {
    let songs = st.db.lock().unwrap().songs_by_ids(&ids).map_err(e)?;
    st.player.send(Cmd::Load(songs, start));
    Ok(())
}

#[tauri::command]
pub fn play_next(st: State<AppState>, id: i64) -> R<()> {
    if let Some(s) = st.db.lock().unwrap().song(id).map_err(e)? {
        st.player.send(Cmd::PlayNext(s));
    }
    Ok(())
}

#[tauri::command]
pub fn enqueue(st: State<AppState>, ids: Vec<i64>) -> R<()> {
    let songs = st.db.lock().unwrap().songs_by_ids(&ids).map_err(e)?;
    st.player.send(Cmd::Enqueue(songs));
    Ok(())
}

/// One entry point for the transport controls.
#[tauri::command]
pub fn player_cmd(st: State<AppState>, action: String, value: Option<f64>) -> R<()> {
    let v = value.unwrap_or(0.0);
    let cmd = match action.as_str() {
        "toggle" => Cmd::Toggle,
        "play" => Cmd::Play,
        "pause" => Cmd::Pause,
        "next" => Cmd::Next,
        "prev" => Cmd::Prev,
        "stop" => Cmd::Stop,
        "seek" => Cmd::Seek(v),
        "jump" => Cmd::Jump(v as usize),
        "volume" => {
            st.settings.lock().unwrap().volume = v as f32;
            st.save_settings();
            Cmd::Volume(v as f32)
        }
        "shuffle" => {
            st.settings.lock().unwrap().shuffle = v != 0.0;
            st.save_settings();
            Cmd::Shuffle(v != 0.0)
        }
        "repeat" => {
            // 0 off, 1 repeat all, 2 repeat one (loop the current song).
            let r = Repeat::from_index(v as i64);
            if st.settings.lock().unwrap().sync_repeat(r) {
                st.save_settings();
            }
            Cmd::Repeat(r)
        }
        other => return Err(format!("unknown action {other}")),
    };
    st.player.send(cmd);
    Ok(())
}

#[tauri::command]
pub fn get_player_state(st: State<AppState>) -> PlayerState {
    st.player.state()
}

// ---------------- downloads ----------------

#[tauri::command]
pub fn start_download(app: AppHandle, st: State<AppState>, url: String, playlist: bool) -> R<u64> {
    let url = url.trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Paste a full link that starts with https://".into());
    }
    let job = st.next_job.fetch_add(1, Ordering::SeqCst);
    let cancel = CancelHandle::default();
    st.jobs.lock().unwrap().insert(job, Job { job, url: url.clone(), ok: 0, last: None, cancel: cancel.clone() });

    std::thread::Builder::new()
        .name(format!("rr-dl-{job}"))
        .spawn(move || {
            let st = app.state::<AppState>();
            let emit = |ev: DlEvent| {
                st.note_download(job, &ev);
                ui::emit_ui(&app, "download-event", ev);
            };

            // 1. Make sure yt-dlp (+ Deno) are installed, and (at most once a
            //    day, only if no other download is using it) up to date.
            //    Android has no yt-dlp: the app finds the streams itself.
            #[cfg(not(target_os = "android"))]
            let tools = {
                let _g = st.tools_lock.lock().unwrap();
                let tools = Tools::ensure(&st.paths.bin, &|msg, f| {
                    emit(DlEvent::Status { job, msg: format!("{msg} {:.0}%", f * 100.0) })
                });
                if let Ok(t) = &tools {
                    let auto = st.settings.lock().unwrap().auto_update_downloader;
                    if auto && st.ytdlp_running.load(Ordering::SeqCst) == 0 {
                        let res = t.auto_update_ytdlp(&st.paths.bin, &|| {
                            emit(DlEvent::Status { job, msg: "Updating the downloader…".into() })
                        });
                        if let AutoUpdate::Failed(why) = res {
                            eprintln!("yt-dlp auto-update skipped: {why}");
                        }
                    }
                    // Counted while we still hold the lock (see AppState).
                    st.ytdlp_running.fetch_add(1, Ordering::SeqCst);
                }
                tools
            };
            #[cfg(not(target_os = "android"))]
            let tools = match tools {
                Ok(t) => t,
                Err(err) => {
                    emit(DlEvent::Done {
                        job,
                        ok: 0,
                        failed: 0,
                        cancelled: false,
                        error: Some(format!("Couldn't set up the downloader (are you online?): {err:#}")),
                        playlist_title: None,
                    });
                    st.jobs.lock().unwrap().remove(&job);
                    return;
                }
            };

            // 2. Download.
            let out_dir = st.music_dir();
            ui::allow_dir(&app, &out_dir);
            let make_playlist = playlist && st.settings.lock().unwrap().playlist_from_download;
            let kind = rr_core::links::prepare(&url, playlist).kind;
            let added: RefCell<Vec<i64>> = RefCell::new(Vec::new());
            let first_song: RefCell<Option<String>> = RefCell::new(None);

            let on_event = |mut ev: DlEvent| {
                if let DlEvent::Done { playlist_title, .. } = &mut ev {
                    if playlist {
                        // "Mix - Song" for Mixes, YouTube's title otherwise.
                        let name = rr_core::links::playlist_name(&kind, playlist_title.as_deref(), first_song.borrow().as_deref());
                        *playlist_title = Some(name);
                    }
                    // Turn a downloaded YouTube playlist or Mix into a local one
                    // (or add new songs to it if it already exists — handy for syncing).
                    let ids = added.borrow();
                    if make_playlist && !ids.is_empty() {
                        let name = playlist_title.clone().unwrap_or_else(|| "Downloaded playlist".into());
                        if let Err(err) = st.db.lock().unwrap().add_downloaded_playlist(&name, &ids) {
                            eprintln!("saving downloaded playlist failed: {err:#}");
                        }
                    }
                    ui::emit_ui(&app, "library-changed", ());
                }
                emit(ev);
            };
            let mut on_item = |meta: rr_core::DownloadedMeta| {
                first_song.borrow_mut().get_or_insert_with(|| meta.title.clone());
                let res = st.db.lock().unwrap().upsert_downloaded(&meta);
                if let Ok(id) = res {
                    added.borrow_mut().push(id);
                }
                ui::emit_ui(&app, "library-changed", ());
            };
            // Songs already in the library (from an earlier try of the same
            // Mix, say) are used as they are, not fetched from YouTube again.
            let have = |yt_id: &str| st.db.lock().unwrap().downloaded(yt_id).ok().flatten();
            let req = Request { job, url: &url, playlist, out_dir: &out_dir, have: Some(&have) };
            #[cfg(not(target_os = "android"))]
            {
                downloader::run(req, &tools, &cancel, &on_event, &mut on_item);
                st.ytdlp_running.fetch_sub(1, Ordering::SeqCst);
            }
            #[cfg(target_os = "android")]
            rr_core::direct::run(req, &*app.state::<crate::mobile::Mobile>(), &cancel, &on_event, &mut on_item);
            st.jobs.lock().unwrap().remove(&job);
        })
        .map_err(e)?;
    Ok(job)
}

#[tauri::command]
#[cfg_attr(not(target_os = "android"), allow(unused_variables))]
pub fn cancel_download(app: AppHandle, st: State<AppState>, job: u64) {
    let Some(cancel) = st.jobs.lock().unwrap().get(&job).map(|j| j.cancel.clone()) else { return };
    cancel.cancel();
    // On Android the link lookup runs in Kotlin; tell it too.
    #[cfg(target_os = "android")]
    app.state::<crate::mobile::Mobile>().cancel_lookup(job);
}

/// Downloads still running, so a newly opened window can show them.
#[tauri::command]
pub fn get_downloads(st: State<AppState>) -> Vec<Job> {
    let mut jobs: Vec<Job> = st.jobs.lock().unwrap().values().cloned().collect();
    jobs.sort_by_key(|j| j.job);
    jobs
}

#[tauri::command]
pub async fn update_downloader(app: AppHandle) -> R<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let _g = st.tools_lock.lock().unwrap();
        if st.ytdlp_running.load(Ordering::SeqCst) > 0 {
            return Err("A download is running. Update once it's finished.".to_string());
        }
        match Tools::installed(&st.paths.bin) {
            Some(t) => t.update_ytdlp_now(&st.paths.bin).map_err(e),
            None => Ok("The downloader will be installed the first time you download something.".into()),
        }
    })
    .await
    .map_err(e)?
}

/// Delete and re-fetch yt-dlp + Deno (fixes a corrupted install).
#[tauri::command]
pub async fn reinstall_downloader(st: State<'_, AppState>) -> R<String> {
    let bin = st.paths.bin.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Tools::remove(&bin);
        Tools::ensure(&bin, &|_, _| {}).map(|_| "Downloader reinstalled.".to_string()).map_err(e)
    })
    .await
    .map_err(e)?
}

/// "Check now" in Settings. Asks before installing anything.
#[tauri::command]
pub async fn check_for_updates(app: AppHandle) -> R<String> {
    #[cfg(desktop)]
    {
        crate::updater::check_and_prompt(&app, true).await
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
        Err("Updates come through the app store on this device.".into())
    }
}

// ---------------- settings & misc ----------------

#[tauri::command]
pub fn get_settings(st: State<AppState>) -> Settings {
    st.settings.lock().unwrap().clone()
}

#[tauri::command]
pub fn save_settings(app: AppHandle, st: State<AppState>, settings: Settings) -> R<()> {
    let old = st.settings.lock().unwrap().clone();
    let settings = settings.keeping_player_fields(&old);
    *st.settings.lock().unwrap() = settings.clone();
    st.save_settings();
    if old.media_keys != settings.media_keys {
        ui::set_media_keys(&app, settings.media_keys);
    }
    if old.mini_on_top != settings.mini_on_top {
        ui::set_mini_on_top(&app, settings.mini_on_top);
    }
    if old.download_dir != settings.download_dir {
        ui::allow_dir(&app, &st.music_dir());
    }
    if old.crossfade_secs != settings.crossfade_secs {
        st.player.send(Cmd::Crossfade(settings.crossfade_secs as f32));
    }
    ui::emit_ui(&app, "settings-changed", settings);
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    music_dir: String,
    data_dir: String,
    downloader_installed: bool,
    version: String,
}

#[tauri::command]
pub fn get_info(app: AppHandle, st: State<AppState>) -> Info {
    Info {
        music_dir: st.music_dir().to_string_lossy().into(),
        data_dir: st.paths.data.to_string_lossy().into(),
        downloader_installed: Tools::installed(&st.paths.bin).is_some(),
        version: app.package_info().version.to_string(),
    }
}

#[tauri::command]
pub fn open_folder(app: AppHandle, st: State<AppState>, which: String) -> R<()> {
    use tauri_plugin_opener::OpenerExt;
    let dir = match which.as_str() {
        "data" => st.paths.data.clone(),
        _ => st.music_dir(),
    };
    let _ = std::fs::create_dir_all(&dir);
    app.opener().open_path(dir.to_string_lossy(), None::<&str>).map_err(e)
}

#[tauri::command]
pub fn toggle_mini(app: AppHandle) {
    ui::toggle_mini(&app);
}

#[tauri::command]
pub fn open_main_window(app: AppHandle) {
    ui::open_main(&app);
}

/// A link shared to the app from another app (Android's Share menu), once.
#[tauri::command]
pub fn take_shared_link(app: AppHandle) -> Option<String> {
    #[cfg(target_os = "android")]
    return crate::mobile::take_shared_link(&app);
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        None
    }
}
