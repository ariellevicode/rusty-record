//! YouTube → audio file downloads via yt-dlp.
//!
//! We grab YouTube's native AAC/M4A audio stream directly, so no ffmpeg
//! re-encoding is needed (faster, smaller install, no quality loss).

use crate::models::DownloadedMeta;
use crate::proc::ProcessTree;
use crate::tools::{quiet_command, Tools};
use serde::Serialize;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum DlEvent {
    /// Free-form status text (setup, fetching playlist info, …).
    Status { job: u64, msg: String },
    Progress { job: u64, title: String, index: u32, count: u32, percent: f32 },
    /// One song finished (it's in the library now).
    Item { job: u64, title: String },
    Done { job: u64, ok: u32, failed: u32, cancelled: bool, error: Option<String>, playlist_title: Option<String> },
}

/// Lets another thread cancel a running download.
#[derive(Clone, Default)]
pub struct CancelHandle {
    /// yt-dlp and whatever it started (Deno). Stopped as a whole.
    child: Arc<Mutex<Option<ProcessTree>>>,
    cancelled: Arc<Mutex<bool>>,
}

impl CancelHandle {
    pub fn cancel(&self) {
        *self.cancelled.lock().unwrap() = true;
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            c.kill();
        }
    }
    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.lock().unwrap()
    }
}

pub struct Request<'a> {
    pub job: u64,
    pub url: &'a str,
    /// Download the whole playlist the link points to.
    pub playlist: bool,
    pub out_dir: &'a Path,
}

/// Is this link a playlist or Mix (or a video inside one)?
pub fn looks_like_playlist(url: &str) -> bool {
    crate::links::parse(url).is_some_and(|l| l.list.is_some())
}

/// Run a download to completion. `on_item` is called for each finished song
/// and should add it to the library. Blocking — call from a worker thread.
pub fn run(
    req: Request,
    tools: &Tools,
    cancel: &CancelHandle,
    on_event: &dyn Fn(DlEvent),
    on_item: &mut dyn FnMut(DownloadedMeta),
) {
    let job = req.job;
    let mut ok = 0u32;
    let mut failed = 0u32;
    let mut playlist_title: Option<String> = None;

    if let Err(e) = std::fs::create_dir_all(req.out_dir) {
        on_event(DlEvent::Done { job, ok, failed, cancelled: false, error: Some(format!("Can't create folder: {e}")), playlist_title });
        return;
    }

    let mut cmd = quiet_command(&tools.ytdlp);
    cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    // No `--no-part`: with it yt-dlp can't tell a finished file from a half
    // one, so songs that are already downloaded get fetched again. Without
    // it they're skipped ("has already been downloaded") but still reported
    // through `--print after_move`, so playlists keep them in order.
    cmd.args(["--no-config", "--newline", "--no-colors", "--ignore-errors", "--no-mtime"]);
    if let Some(deno) = &tools.deno {
        cmd.arg("--js-runtimes").arg(format!("deno:{}", deno.display()));
    }
    // Clean link (no si=/pp=… junk); Mixes get a batch limit (see links.rs).
    let link = crate::links::prepare(req.url, req.playlist);
    cmd.arg(if link.playlist { "--yes-playlist" } else { "--no-playlist" });
    cmd.args(&link.args);
    // Native AAC audio (format 140 on YouTube); fall back to any m4a/mp4 audio.
    cmd.args(["-f", "bestaudio[ext=m4a]/bestaudio[acodec^=mp4a]/140"]);
    cmd.args(["--write-thumbnail", "-o", "%(id)s.%(ext)s", "-o", "thumbnail:%(id)s.%(ext)s"]);
    cmd.arg("-P").arg(req.out_dir);
    cmd.args([
        "--progress",
        "--progress-template",
        "download:RRPROG|%(info.playlist_index)s|%(info.n_entries)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(info.title)s",
        "--print",
        "after_move:RRDONE %(.{id,title,uploader,artist,creator,duration,filepath,playlist_title})j",
    ]);
    cmd.arg("--").arg(&link.url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());

    on_event(DlEvent::Status { job, msg: "Looking up the link…".into() });
    let mut child = match ProcessTree::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => {
            on_event(DlEvent::Done { job, ok, failed, cancelled: false, error: Some(format!("Couldn't start yt-dlp: {e}")), playlist_title });
            return;
        }
    };
    let stdout = child.child_mut().stdout.take().unwrap();
    let stderr = child.child_mut().stderr.take().unwrap();
    *cancel.child.lock().unwrap() = Some(child);
    if cancel.is_cancelled() {
        // Cancelled while yt-dlp was starting.
        cancel.cancel();
    }

    // When yt-dlp exits, end anything it left behind (a Deno still running
    // would also keep our pipes open, so the loop below would never finish).
    let watched = cancel.child.clone();
    let watcher = std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(500));
        let mut guard = watched.lock().unwrap();
        match guard.as_mut() {
            Some(tree) => match tree.try_wait() {
                Ok(None) => {}
                _ => {
                    tree.kill();
                    return;
                }
            },
            None => return,
        }
    });

    // yt-dlp may write progress to stdout or stderr depending on version and
    // flags, so read both and merge them into one stream of lines.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let tx2 = tx.clone();
    let t_out = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let t_err = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx2.send(line);
        }
    });

    let mut errors: Vec<String> = Vec::new();
    let mut last_emit = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut last_index = 0u32;
    for line in rx {
        if let Some(p) = parse_progress(&line) {
            // Throttle UI updates to ~6/s (but always report a new song).
            if p.1 != last_index || last_emit.elapsed().as_millis() >= 150 {
                last_index = p.1;
                last_emit = std::time::Instant::now();
                on_event(DlEvent::Progress { job, title: p.0, index: p.1, count: p.2, percent: p.3 });
            }
        } else if let Some(json) = line.strip_prefix("RRDONE ") {
            match parse_done(json, req.out_dir) {
                Some(meta) => {
                    if playlist_title.is_none() {
                        playlist_title = meta.playlist_title.clone();
                    }
                    let title = meta.title.clone();
                    on_item(meta);
                    ok += 1;
                    on_event(DlEvent::Item { job, title });
                }
                None => failed += 1,
            }
        } else if let Some(rest) = line.strip_prefix("ERROR: ") {
            errors.push(rest.to_string());
        }
    }
    let _ = t_out.join();
    let _ = t_err.join();

    let tree = cancel.child.lock().unwrap().take();
    let status = tree.map(|mut c| {
        let s = c.wait();
        drop(c); // ends anything still left
        s
    });
    let _ = watcher.join();
    failed += errors.len() as u32;
    let cancelled = cancel.is_cancelled();
    let error = if cancelled {
        None
    } else if ok == 0 {
        Some(match errors.last() {
            Some(e) => friendly_error(e),
            None => match status {
                Some(Ok(s)) if !s.success() => format!("yt-dlp exited with {s}"),
                _ => "Nothing was downloaded. Is the link right?".into(),
            },
        })
    } else {
        None
    };
    on_event(DlEvent::Done { job, ok, failed, cancelled, error, playlist_title });
}

/// Parse an `RRPROG|index|count|downloaded|total|estimate|title` line.
/// Returns (title, index, count, percent).
fn parse_progress(line: &str) -> Option<(String, u32, u32, f32)> {
    let rest = &line[line.find("RRPROG|")? + 7..];
    let f: Vec<&str> = rest.splitn(6, '|').collect();
    let num = |i: usize| f.get(i).and_then(|s| s.trim().parse::<f64>().ok());
    let index = num(0).unwrap_or(1.0).max(1.0) as u32;
    let count = num(1).unwrap_or(1.0).max(1.0) as u32;
    let done = num(2).unwrap_or(0.0);
    let total = num(3).or(num(4)).filter(|t| *t > 0.0);
    let title = f.get(5).unwrap_or(&"").to_string();
    let percent = total.map(|t| (done / t * 100.0).clamp(0.0, 100.0) as f32).unwrap_or(0.0);
    Some((title, index, count, percent))
}

pub(crate) fn friendly_error(e: &str) -> String {
    let lower = e.to_lowercase();
    if lower.contains(" rdmm") {
        "This Mix couldn't be opened. Personal mixes (\"My Mix\") need a sign-in; try the Mix link from a song instead.".into()
    } else if lower.contains("private video") || lower.contains("sign in") {
        format!("This video/playlist needs a sign-in or is private. ({e})")
    } else if lower.contains("unsupported url") || lower.contains("is not a valid url") {
        "That doesn't look like a YouTube link.".into()
    } else if lower.contains("requested format is not available") || lower.contains("signature") || lower.contains("challenge") {
        format!("YouTube changed something. Try Settings → Update downloader. ({e})")
    } else {
        e.to_string()
    }
}

fn parse_done(json: &str, out_dir: &Path) -> Option<DownloadedMeta> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string).filter(|x| !x.is_empty() && x != "NA");
    let id = s("id")?;
    let filepath = s("filepath")?;
    let artist = s("artist")
        .or_else(|| s("creator"))
        .or_else(|| s("uploader").map(|u| u.trim_end_matches(" - Topic").to_string()))
        .unwrap_or_default();
    Some(DownloadedMeta {
        thumb: find_thumb(out_dir, &id),
        title: s("title").unwrap_or_else(|| id.clone()),
        artist,
        duration: v.get("duration").and_then(|d| d.as_f64()).unwrap_or(0.0),
        filepath,
        playlist_title: s("playlist_title"),
        id,
    })
}

fn find_thumb(dir: &Path, id: &str) -> Option<String> {
    ["webp", "jpg", "jpeg", "png"]
        .iter()
        .map(|ext| dir.join(format!("{id}.{ext}")))
        .find(|p| p.is_file())
        .map(|p: PathBuf| p.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_print_line() {
        let m = parse_done(
            r#"{"id":"abc","title":"Hi","uploader":"Band - Topic","duration":61.5,"filepath":"C:\\m\\abc.m4a","playlist_title":"NA"}"#,
            Path::new("/nonexistent"),
        )
        .unwrap();
        assert_eq!(m.artist, "Band");
        assert_eq!(m.duration, 61.5);
        assert_eq!(m.playlist_title, None);
        assert!(looks_like_playlist("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc"));
        assert!(!looks_like_playlist("https://youtu.be/dQw4w9WgXcQ"));
        assert!(looks_like_playlist("https://youtube.com/playlist?list=RD_e2zsZGYQ_g&playnext=1&si=x"));
        let p = parse_progress("RRPROG|3|10|500|1000|NA|My | Song").unwrap();
        assert_eq!((p.0.as_str(), p.1, p.2, p.3), ("My | Song", 3, 10, 50.0));
        let p = parse_progress("RRPROG|NA|NA|10|NA|40|x").unwrap();
        assert_eq!((p.1, p.2, p.3), (1, 1, 25.0));
    }

    /// A Mix link from the share button reaches yt-dlp as a clean watch link
    /// with a batch limit, and still keeps already-downloaded songs.
    #[cfg(target_os = "linux")]
    #[test]
    fn mix_link_is_cleaned_and_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rr-mix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let args_file = dir.join("args.txt");
        let script = dir.join("fake-yt-dlp");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done > '{}'\necho 'RRDONE {{\"id\":\"a\",\"title\":\"A\",\"filepath\":\"/x/a.m4a\",\"playlist_title\":\"Mix - A\"}}'\n",
                args_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools { ytdlp: script, deno: None };
        let titles = std::cell::RefCell::new(Vec::new());
        let mut items = 0;
        run(
            Request {
                job: 1,
                url: "https://youtube.com/playlist?list=RD_e2zsZGYQ_g&playnext=1&si=bei-VhAwlzO-i2pv",
                playlist: true,
                out_dir: &dir,
            },
            &tools,
            &CancelHandle::default(),
            &|ev| {
                if let DlEvent::Done { playlist_title, .. } = ev {
                    titles.borrow_mut().push(playlist_title);
                }
            },
            &mut |_| items += 1,
        );
        let args: Vec<String> = std::fs::read_to_string(&args_file).unwrap().lines().map(str::to_string).collect();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(items, 1);
        assert_eq!(titles.into_inner(), vec![Some("Mix - A".to_string())]);
        assert!(args.contains(&"--yes-playlist".to_string()));
        let i = args.iter().position(|a| a == "--playlist-items").expect("batch limit");
        assert_eq!(args[i + 1], "1:50");
        assert_eq!(args.last().unwrap(), "https://www.youtube.com/watch?v=_e2zsZGYQ_g&list=RD_e2zsZGYQ_g");
        assert!(!args.iter().any(|a| a == "--no-part"), "already-downloaded songs must stay skipped");
    }

    /// A fake yt-dlp that leaves a helper running (like Deno) holding our
    /// pipes. The download must still finish, and the helper must be gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_keeps_running_after_a_download() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rr-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("helper.pid");
        let script = dir.join("fake-yt-dlp");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 60 &\necho $! > '{}'\necho 'RRDONE {{\"id\":\"a\",\"title\":\"A\",\"filepath\":\"/x/a.m4a\"}}'\nexit 0\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools { ytdlp: script, deno: None };
        let cancel = CancelHandle::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let out_dir = dir.clone();
        std::thread::spawn(move || {
            let mut items = 0;
            run(
                Request { job: 1, url: "https://example.com", playlist: false, out_dir: &out_dir },
                &tools,
                &cancel,
                &|_| {},
                &mut |_| items += 1,
            );
            let _ = tx.send(items);
        });
        let items = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("download never finished");
        assert_eq!(items, 1);
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let alive = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|st| !st.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'))
            .unwrap_or(false);
        assert!(!alive, "helper still running");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
