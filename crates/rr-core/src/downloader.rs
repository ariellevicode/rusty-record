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
    /// What yt-dlp printed before it failed, sent just before a `Done` with an
    /// error so the app can show it under "Details".
    Log { job: u64, text: String },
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

/// Looks up a song in the library by YouTube id.
pub type Have<'a> = dyn Fn(&str) -> Option<DownloadedMeta> + 'a;

pub struct Request<'a> {
    pub job: u64,
    pub url: &'a str,
    /// Download the whole playlist the link points to.
    pub playlist: bool,
    pub out_dir: &'a Path,
    /// A song already in the library, by YouTube id, if its file is still
    /// there. Songs of a Mix found here aren't asked from YouTube again.
    pub have: Option<&'a Have<'a>>,
}

/// Is this link a playlist or Mix (or a video inside one)?
pub fn looks_like_playlist(url: &str) -> bool {
    crate::links::parse(url).is_some_and(|l| l.list.is_some())
}

/// How long reading a Mix's song list may take. A Mix has no end, and
/// YouTube can keep handing out pages, so after this we go with what we have.
pub const MIX_LOOKUP_LIMIT: Duration = Duration::from_secs(60);
/// yt-dlp printing nothing at all for this long means it's stuck.
pub const STALL_LIMIT: Duration = Duration::from_secs(180);

/// Time limits, so tests can use short ones.
#[derive(Clone, Copy)]
pub struct Limits {
    pub mix_lookup: Duration,
    pub stall: Duration,
    /// Shortest and longest pause between two songs of a list.
    pub pause: (Duration, Duration),
}

/// Pause between two songs of a list: a random time in this range.
pub const SONG_PAUSE: (Duration, Duration) = (Duration::from_secs(4), Duration::from_secs(10));

impl Default for Limits {
    fn default() -> Self {
        Limits { mix_lookup: MIX_LOOKUP_LIMIT, stall: STALL_LIMIT, pause: SONG_PAUSE }
    }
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
    run_with(req, tools, cancel, on_event, on_item, Limits::default())
}

pub fn run_with(
    req: Request,
    tools: &Tools,
    cancel: &CancelHandle,
    on_event: &dyn Fn(DlEvent),
    on_item: &mut dyn FnMut(DownloadedMeta),
    limits: Limits,
) {
    let job = req.job;
    let done = |ok, failed, cancelled, error: Option<String>, playlist_title| {
        on_event(DlEvent::Done { job, ok, failed, cancelled, error, playlist_title })
    };

    if let Err(e) = std::fs::create_dir_all(req.out_dir) {
        done(0, 0, false, Some(format!("Can't create folder: {e}")), None);
        return;
    }

    // Clean link (no si=/pp=… junk); see links.rs.
    let link = crate::links::prepare(req.url, req.playlist);
    on_event(DlEvent::Status { job, msg: "Looking up the link…".into() });
    let mut said = Said::default();

    if !(link.kind == crate::links::LinkKind::Mix && link.playlist) {
        // One song, or a normal playlist: one yt-dlp run.
        let mut args = vec![if link.playlist { "--yes-playlist" } else { "--no-playlist" }.to_string()];
        args.extend(link.args.iter().cloned());
        if link.playlist {
            // yt-dlp's own pause before each song, so YouTube isn't asked
            // for song after song with no break.
            args.extend([
                "--sleep-interval".to_string(),
                limits.pause.0.as_secs().to_string(),
                "--max-sleep-interval".to_string(),
                limits.pause.1.as_secs().max(limits.pause.0.as_secs()).to_string(),
            ]);
        }
        let r = run_once(&req, tools, cancel, on_event, on_item, limits, &args, std::slice::from_ref(&link.url), None, &mut said);
        let cancelled = cancel.is_cancelled();
        let error = if cancelled {
            None
        } else if r.stopped_for_bot {
            Some(blocked_message(r.ok, None))
        } else if r.ok == 0 {
            Some(r.error(limits))
        } else {
            None
        };
        if error.is_some() {
            said.send(job, on_event);
        }
        return done(r.ok, r.failed, cancelled, error, r.playlist_title);
    }

    // A Mix: read its songs first (bounded in songs *and* time), then
    // download them one by one, each in its own yt-dlp run, exactly like
    // "Just this song", with a pause in between. All 50 in one yt-dlp run,
    // back to back, got every song refused by YouTube's "not a bot" check
    // while single songs still worked.
    let (ids, title) = match list_mix(&link.url, tools, cancel, job, on_event, limits) {
        MixList::Cancelled => return done(0, 0, true, None, None),
        MixList::Failed(e) => return done(0, 0, false, Some(e), None),
        MixList::Found { ids, title } => (ids, title),
    };
    let total = ids.len() as u32;
    let (mut ok, mut failed) = (0u32, 0u32);
    let mut refused_in_a_row = 0u32;
    let mut blocked = false;
    let mut last_error: Option<String> = None;
    let mut asked_youtube = false;
    for (i, id) in ids.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let index = i as u32 + 1;
        // Already in the library (say, from an earlier try that YouTube
        // stopped): use it, and don't ask YouTube for it again.
        if let Some(meta) = req.have.and_then(|have| have(id)) {
            let title = meta.title.clone();
            on_item(meta);
            ok += 1;
            on_event(DlEvent::Item { job, title });
            continue;
        }
        if asked_youtube {
            let waited = wait_between_songs(limits.pause, cancel, &|left| {
                on_event(DlEvent::Status { job, msg: format!("Song {index} of {total} starts in {left} s (a short pause between songs keeps YouTube from blocking the download)") })
            });
            if !waited {
                break;
            }
        }
        asked_youtube = true;
        let url = format!("https://www.youtube.com/watch?v={id}");
        let r = run_once(&req, tools, cancel, on_event, on_item, limits, &["--no-playlist".to_string()], &[url], Some((index, total)), &mut said);
        if cancel.is_cancelled() {
            ok += r.ok;
            break;
        }
        if r.ok > 0 {
            ok += r.ok;
            refused_in_a_row = 0;
            continue;
        }
        failed += 1;
        last_error = Some(r.error(limits));
        if r.refused_in_a_row > 0 {
            refused_in_a_row += 1;
            if refused_in_a_row >= BOT_REFUSALS_TO_STOP {
                blocked = true;
                break;
            }
        } else {
            refused_in_a_row = 0;
        }
    }
    let cancelled = cancel.is_cancelled();
    let error = if cancelled {
        None
    } else if blocked {
        Some(blocked_message(ok, Some(total)))
    } else if ok == 0 {
        Some(last_error.unwrap_or_else(|| "Nothing was downloaded. Is the link right?".into()))
    } else {
        None
    };
    if error.is_some() {
        said.send(job, on_event);
    }
    done(ok, failed, cancelled, error, title);
}

/// Stop a list after this many songs in a row hit YouTube's "not a bot"
/// check: from then on it refuses the rest too, and asking again and again
/// only makes it last longer.
pub const BOT_REFUSALS_TO_STOP: u32 = 2;

/// Is this YouTube's "Sign in to confirm you're not a bot" refusal?
pub(crate) fn is_bot_check(e: &str) -> bool {
    let lower = e.to_lowercase();
    lower.contains("not a bot") || lower.contains("notbot")
}

/// What to say when YouTube's bot check stopped a list part way.
pub(crate) fn blocked_message(ok: u32, total: Option<u32>) -> String {
    let saved = match total {
        Some(t) => format!("{ok} of {t} songs are saved"),
        None if ok == 1 => "1 song is saved".to_string(),
        None => format!("{ok} songs are saved"),
    };
    format!(
        "YouTube started refusing songs with its \"confirm you're not a bot\" check, so the download stopped. {saved}. \
         Try the same link again in an hour or so: songs you already have are skipped."
    )
}

/// Wait a random time in `range` between two songs, telling `on_tick` the
/// seconds left. Returns false if the download was cancelled meanwhile.
pub(crate) fn wait_between_songs(range: (Duration, Duration), cancel: &CancelHandle, on_tick: &dyn Fn(u64)) -> bool {
    let (lo, hi) = (range.0, range.1.max(range.0));
    let spread = (hi - lo).as_millis() as u64;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as u64).unwrap_or(0);
    let wait = lo + Duration::from_millis(if spread == 0 { 0 } else { nanos % (spread + 1) });
    let end = std::time::Instant::now() + wait;
    let mut last_told = u64::MAX;
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        let secs = left.as_secs() + u64::from(left.subsec_millis() > 0);
        if secs != last_told {
            last_told = secs;
            on_tick(secs);
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
    }
}

/// What one yt-dlp run came to.
#[derive(Default)]
struct Outcome {
    ok: u32,
    failed: u32,
    errors: Vec<String>,
    start_error: Option<String>,
    stalled: bool,
    last_line: String,
    exit: Option<String>,
    playlist_title: Option<String>,
    /// Songs refused by the bot check since the last one that worked.
    refused_in_a_row: u32,
    /// We ended the run because of the bot check.
    stopped_for_bot: bool,
}

impl Outcome {
    /// The error to show when nothing was downloaded.
    fn error(&self, limits: Limits) -> String {
        if let Some(e) = &self.start_error {
            return e.clone();
        }
        if self.stalled {
            return format!(
                "YouTube stopped answering for {} minutes, so the download was stopped. Try again in a bit.{}",
                limits.stall.as_secs() / 60,
                last_said(&self.last_line)
            );
        }
        match self.errors.last() {
            Some(e) => friendly_error(e),
            None => match &self.exit {
                Some(s) => format!("yt-dlp exited with {s}"),
                None => "Nothing was downloaded. Is the link right?".into(),
            },
        }
    }
}

/// Run yt-dlp once on `targets`. `numbered` is (song, of) when this run is
/// one song of a list we're going through ourselves.
#[allow(clippy::too_many_arguments)]
fn run_once(
    req: &Request,
    tools: &Tools,
    cancel: &CancelHandle,
    on_event: &dyn Fn(DlEvent),
    on_item: &mut dyn FnMut(DownloadedMeta),
    limits: Limits,
    args: &[String],
    targets: &[String],
    numbered: Option<(u32, u32)>,
    said: &mut Said,
) -> Outcome {
    let job = req.job;
    let mut out = Outcome::default();
    let mut cmd = ytdlp_command(tools);
    // No `--no-part`: with it yt-dlp can't tell a finished file from a half
    // one, so songs that are already downloaded get fetched again. Without
    // it they're skipped ("has already been downloaded") but still reported
    // through `--print after_move`, so playlists keep them in order.
    cmd.args(args);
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
    cmd.arg("--").args(targets);

    let lines = match Lines::start(&mut cmd, cancel) {
        Ok(l) => l,
        Err(e) => {
            out.start_error = Some(format!("Couldn't start yt-dlp: {e}"));
            return out;
        }
    };

    let mut last_emit = std::time::Instant::now() - Duration::from_secs(1);
    let mut last_index = 0u32;
    loop {
        let line = match lines.rx.recv_timeout(limits.stall) {
            Ok(l) => l,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Nothing at all for minutes: stop it rather than spin forever.
                out.stalled = true;
                kill_running(cancel);
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if !line.trim().is_empty() {
            out.last_line = line.clone();
        }
        said.note(&line);
        if let Some(mut p) = parse_progress(&line) {
            if let Some((index, count)) = numbered {
                // Songs are passed one by one, so yt-dlp doesn't number them.
                p.1 = index;
                p.2 = count;
            }
            // Throttle UI updates to ~6/s (but always report a new song).
            if p.1 != last_index || last_emit.elapsed().as_millis() >= 150 {
                last_index = p.1;
                last_emit = std::time::Instant::now();
                on_event(DlEvent::Progress { job, title: p.0, index: p.1, count: p.2, percent: p.3 });
            }
        } else if let Some(json) = line.strip_prefix("RRDONE ") {
            match parse_done(json, req.out_dir) {
                Some(meta) => {
                    if out.playlist_title.is_none() {
                        out.playlist_title = meta.playlist_title.clone();
                    }
                    let title = meta.title.clone();
                    on_item(meta);
                    out.ok += 1;
                    out.refused_in_a_row = 0;
                    on_event(DlEvent::Item { job, title });
                }
                None => out.failed += 1,
            }
        } else if let Some(rest) = line.strip_prefix("ERROR: ") {
            out.errors.push(rest.to_string());
            out.failed += 1;
            if is_bot_check(rest) {
                out.refused_in_a_row += 1;
                if numbered.is_none() && out.refused_in_a_row >= BOT_REFUSALS_TO_STOP && !out.stopped_for_bot {
                    // A playlist yt-dlp goes through itself: stop it too.
                    out.stopped_for_bot = true;
                    kill_running(cancel);
                }
            }
        } else if out.ok == 0 && out.failed == 0 && last_index == 0 && numbered.is_none() {
            if let Some(msg) = lookup_status(&line) {
                on_event(DlEvent::Status { job, msg });
            }
        }
    }
    if let Some(Ok(s)) = lines.finish(cancel) {
        if !s.success() {
            out.exit = Some(s.to_string());
        }
    }
    out
}

fn ytdlp_command(tools: &Tools) -> std::process::Command {
    let mut cmd = quiet_command(&tools.ytdlp);
    // Ask for UTF-8 output. Otherwise yt-dlp writes song titles in the
    // Windows code page (é, ’, Hebrew …), which isn't valid UTF-8. Not every
    // line obeys (progress lines don't), so `read_lines` copes with any bytes.
    cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    cmd.args(["--no-config", "--newline", "--no-colors", "--ignore-errors", "--no-mtime"]);
    cmd.args(["--encoding", "utf-8"]);
    if let Some(deno) = &tools.deno {
        cmd.arg("--js-runtimes").arg(format!("deno:{}", deno.display()));
    }
    cmd
}

/// Turn yt-dlp's chatter while it reads a link into something to show, so
/// a slow lookup visibly moves.
fn lookup_status(line: &str) -> Option<String> {
    if line.contains("Downloading page") || line.contains("Downloading API JSON") {
        Some("Reading the list…".into())
    } else if line.contains("Downloading webpage") || line.contains("Extracting URL") {
        Some("Looking up the link…".into())
    } else if line.contains("Solving JS challenges") || line.contains("[jsc") {
        Some("Getting past YouTube's checks…".into())
    } else {
        None
    }
}

enum MixList {
    Found { ids: Vec<String>, title: Option<String> },
    Failed(String),
    Cancelled,
}

/// Read up to `MIX_BATCH` song ids from a Mix without downloading anything.
/// Stops as soon as it has enough songs, when the time limit is up (keeping
/// what it found), or when yt-dlp is done.
fn list_mix(url: &str, tools: &Tools, cancel: &CancelHandle, job: u64, on_event: &dyn Fn(DlEvent), limits: Limits) -> MixList {
    let batch = crate::links::MIX_BATCH as usize;
    let mut cmd = ytdlp_command(tools);
    // --lazy-playlist prints each song as soon as it's found, instead of
    // after the whole list (which, for a Mix, may never come).
    cmd.args(["--flat-playlist", "--lazy-playlist", "--yes-playlist", "-I", &format!("1:{batch}")]);
    cmd.args(["--print", "RRID %(id)s|%(playlist_title)s"]);
    cmd.arg("--").arg(url);
    on_event(DlEvent::Status { job, msg: "Reading the Mix…".into() });
    let lines = match Lines::start(&mut cmd, cancel) {
        Ok(l) => l,
        Err(e) => return MixList::Failed(format!("Couldn't start yt-dlp: {e}")),
    };
    let deadline = std::time::Instant::now() + limits.mix_lookup;
    let mut ids: Vec<String> = Vec::new();
    let mut title: Option<String> = None;
    let mut errors: Vec<String> = Vec::new();
    let mut timed_out = false;
    let mut last_line = String::new();
    let mut said = Said::default();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let line = match lines.rx.recv_timeout(left.min(limits.stall)) {
            Ok(l) => l,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if !line.trim().is_empty() {
            last_line = line.clone();
        }
        said.note(&line);
        if let Some(rest) = line.strip_prefix("RRID ") {
            let (id, t) = rest.split_once('|').unwrap_or((rest, ""));
            let id = id.trim();
            if id.len() == 11 && !ids.iter().any(|x| x == id) {
                ids.push(id.to_string());
                on_event(DlEvent::Status { job, msg: format!("Reading the Mix… {} songs found", ids.len()) });
            }
            let t = t.trim();
            if title.is_none() && !t.is_empty() && t != "NA" {
                title = Some(t.to_string());
            }
            if ids.len() >= batch {
                break;
            }
        } else if let Some(rest) = line.strip_prefix("ERROR: ") {
            errors.push(rest.to_string());
        }
    }
    // Enough songs, out of time, or done: either way, stop yt-dlp.
    kill_running(cancel);
    let _ = lines.finish(cancel);
    if cancel.is_cancelled() {
        return MixList::Cancelled;
    }
    if !ids.is_empty() {
        return MixList::Found { ids, title };
    }
    said.send(job, on_event);
    MixList::Failed(match errors.last() {
        Some(e) => friendly_error(e),
        None if timed_out => format!(
            "YouTube didn't list this Mix's songs within {} seconds. Try again, or use \"Just this song\".{}",
            limits.mix_lookup.as_secs(),
            last_said(&last_line)
        ),
        None => "This Mix came back empty. Try again, or use \"Just this song\".".into(),
    })
}

/// Forward every line from `pipe`, whatever bytes are in it. Stopping at a
/// line that isn't valid UTF-8 (what `BufRead::lines` does) closed our end of
/// the pipe, and yt-dlp's next write then failed: on Windows that's
/// "Unable to download video: [Errno 22] Invalid argument", and a Mix sat on
/// "Looking up the link" while every song failed the same way.
fn read_lines(pipe: impl std::io::Read + Send + 'static, tx: std::sync::mpsc::Sender<String>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for raw in BufReader::new(pipe).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&raw);
            let _ = tx.send(line.trim_end_matches('\r').to_string());
        }
    })
}

/// The last lines yt-dlp printed (not our own progress lines), to show with
/// an error so a failure can be looked into. The Android path keeps each
/// song's original error here too, for the same Details section.
#[derive(Default)]
pub(crate) struct Said(std::collections::VecDeque<String>);

impl Said {
    const KEEP: usize = 40;

    pub(crate) fn note(&mut self, line: &str) {
        let line = line.trim_end();
        if line.trim().is_empty() || line.starts_with("RRPROG") || line.starts_with("RRDONE ") || line.starts_with("RRID ") {
            return;
        }
        if self.0.len() == Self::KEEP {
            self.0.pop_front();
        }
        self.0.push_back(line.chars().take(500).collect());
    }

    fn text(&self) -> String {
        self.0.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
    }

    pub(crate) fn send(&self, job: u64, on_event: &dyn Fn(DlEvent)) {
        if !self.0.is_empty() {
            on_event(DlEvent::Log { job, text: self.text() });
        }
    }
}

/// " (Last thing yt-dlp said: …)", so a stuck download says where it stuck.
fn last_said(line: &str) -> String {
    let line = line.trim();
    if line.is_empty() {
        return String::new();
    }
    let short: String = line.chars().take(160).collect();
    format!(" (Last thing yt-dlp said: {short})")
}

/// End the running yt-dlp (and whatever it started) without marking the
/// download as cancelled by the user.
fn kill_running(cancel: &CancelHandle) {
    if let Some(c) = cancel.child.lock().unwrap().as_mut() {
        c.kill();
    }
}

/// A running yt-dlp whose stdout and stderr come in as one stream of lines.
struct Lines {
    rx: std::sync::mpsc::Receiver<String>,
    readers: Vec<std::thread::JoinHandle<()>>,
    watcher: std::thread::JoinHandle<()>,
}

impl Lines {
    fn start(cmd: &mut std::process::Command, cancel: &CancelHandle) -> std::io::Result<Lines> {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
        let mut child = ProcessTree::spawn(cmd)?;
        let stdout = child.child_mut().stdout.take().unwrap();
        let stderr = child.child_mut().stderr.take().unwrap();
        *cancel.child.lock().unwrap() = Some(child);
        if cancel.is_cancelled() {
            // Cancelled while yt-dlp was starting.
            cancel.cancel();
        }

        // When yt-dlp exits, end anything it left behind (a Deno still running
        // would also keep our pipes open, so reading would never finish).
        let watched = cancel.child.clone();
        let watcher = std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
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

        // yt-dlp may write progress to stdout or stderr depending on version
        // and flags, so read both and merge them into one stream of lines.
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let readers = vec![read_lines(stdout, tx.clone()), read_lines(stderr, tx)];
        Ok(Lines { rx, readers, watcher })
    }

    /// Wait for yt-dlp to end (kill it first to stop early) and clean up.
    fn finish(self, cancel: &CancelHandle) -> Option<std::io::Result<std::process::ExitStatus>> {
        // Drain what's left so the readers see the pipes close.
        while self.rx.recv_timeout(Duration::from_millis(50)).is_ok() {}
        for r in self.readers {
            let _ = r.join();
        }
        let tree = cancel.child.lock().unwrap().take();
        let status = tree.map(|mut c| {
            let s = c.wait();
            drop(c); // ends anything still left
            s
        });
        let _ = self.watcher.join();
        status
    }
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
    if is_bot_check(e) {
        "YouTube asked to confirm you're not a bot and didn't let this download. Try again in an hour or so.".into()
    } else if lower.contains(" rdmm") {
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

    const NO_PAUSE: (Duration, Duration) = (Duration::ZERO, Duration::ZERO);

    /// Default limits without the pause between songs, so tests run fast.
    fn quick() -> Limits {
        Limits { pause: NO_PAUSE, ..Limits::default() }
    }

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

    #[cfg(target_os = "linux")]
    struct Fake {
        dir: PathBuf,
        tools: Tools,
    }

    /// A fake yt-dlp. `lister` runs for the Mix lookup (`--flat-playlist`);
    /// the download call prints one finished song per link it gets (or the
    /// "not a bot" refusal, once a file named `refuse` exists). The lookup's
    /// arguments are saved in list.txt; every download run adds a line "RUN"
    /// and its arguments, one per line, to dl.txt.
    #[cfg(target_os = "linux")]
    fn fake(name: &str, lister: &str) -> Fake {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.display();
        let script = dir.join("fake-yt-dlp");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case " $* " in
*" --flat-playlist "*)
  for a in "$@"; do echo "$a"; done > '{d}/list.txt'
{lister}
  ;;
*)
  echo "RUN" >> '{d}/dl.txt'
  for a in "$@"; do echo "$a"; done >> '{d}/dl.txt'
  for a in "$@"; do
    case "$a" in https://www.youtube.com/watch\?v=*)
      id=${{a#*v=}}
      if [ -e '{d}/refuse' ]; then
        echo "ERROR: [youtube] $id: Sign in to confirm you’re not a bot. This helps protect our community." >&2
        continue
      fi
      echo "RRDONE {{\"id\":\"$id\",\"title\":\"T $id\",\"filepath\":\"/x/$id.m4a\",\"playlist_title\":\"NA\"}}"
    esac
  done
  ;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fake { tools: Tools { ytdlp: script, deno: None }, dir }
    }

    #[cfg(target_os = "linux")]
    impl Fake {
        /// Run a download; returns (songs added, the Done event, seconds taken).
        fn run(&self, url: &str, playlist: bool, limits: Limits) -> (u32, DlEvent, f64) {
            let done = std::cell::RefCell::new(None);
            let mut items = 0;
            let t = std::time::Instant::now();
            run_with(
                Request { job: 1, url, playlist, out_dir: &self.dir, have: None },
                &self.tools,
                &CancelHandle::default(),
                &|ev| {
                    if matches!(ev, DlEvent::Done { .. }) {
                        *done.borrow_mut() = Some(ev);
                    }
                },
                &mut |_| items += 1,
                limits,
            );
            (items, done.into_inner().expect("no Done event"), t.elapsed().as_secs_f64())
        }
        fn args(&self, file: &str) -> Vec<String> {
            std::fs::read_to_string(self.dir.join(file)).unwrap_or_default().lines().map(str::to_string).collect()
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(target_os = "linux")]
    const SHARE_LINK: &str = "https://youtube.com/playlist?list=RD_e2zsZGYQ_g&playnext=1&si=bei-VhAwlzO-i2pv";

    /// The Mix from the share button never ends and repeats songs. We still
    /// take exactly 50 different songs, stop the lookup, and download them.
    #[cfg(target_os = "linux")]
    #[test]
    fn endless_mix_gives_fifty_songs() {
        let f = fake(
            "endless",
            r#"  i=0
  while true; do
    i=$((i+1)); printf 'RRID id%09d|Mix - Seed\n' $i; printf 'RRID id%09d|Mix - Seed\n' 1; sleep 0.01
  done"#,
        );
        let (items, done, secs) = f.run(SHARE_LINK, true, quick());
        assert_eq!(items, 50);
        assert!(secs < 20.0, "took {secs}s");
        let DlEvent::Done { ok, error, playlist_title, .. } = done else { unreachable!() };
        assert_eq!((ok, error), (50, None));
        assert_eq!(playlist_title.as_deref(), Some("Mix - Seed"));
        let list = f.args("list.txt");
        assert_eq!(list.last().unwrap(), "https://www.youtube.com/watch?v=_e2zsZGYQ_g&list=RD_e2zsZGYQ_g");
        assert!(list.contains(&"--lazy-playlist".to_string()));
        let dl = f.args("dl.txt");
        assert!(dl.contains(&"--no-playlist".to_string()));
        assert!(!dl.iter().any(|a| a == "--no-part"), "already-downloaded songs must stay skipped");
        let links: Vec<&String> = dl.iter().filter(|a| a.starts_with("https://")).collect();
        assert_eq!(links.len(), 50);
        assert_eq!(links[0], "https://www.youtube.com/watch?v=id000000001");
        // Each song in its own yt-dlp run, like "Just this song".
        assert_eq!(dl.iter().filter(|a| *a == "RUN").count(), 50);
    }

    /// A three-song Mix for the tests below.
    #[cfg(target_os = "linux")]
    const THREE: &str = "  printf 'RRID aaaaaaaaaaa|Mix - A\\nRRID bbbbbbbbbbb|Mix - A\\nRRID ccccccccccc|Mix - A\\n'";

    /// Songs of a Mix are spaced out: a pause before every song but the first.
    #[cfg(target_os = "linux")]
    #[test]
    fn mix_songs_are_spaced_out() {
        let f = fake("paced", THREE);
        let pause = Duration::from_millis(400);
        let (items, done, secs) = f.run(SHARE_LINK, true, Limits { pause: (pause, pause), ..Limits::default() });
        assert_eq!(items, 3);
        assert!(secs >= 0.8, "two pauses expected, took {secs}s");
        let DlEvent::Done { error, .. } = done else { unreachable!() };
        assert_eq!(error, None);
    }

    /// Once YouTube's bot check refuses two songs in a row, the Mix stops
    /// there instead of asking for every other song too.
    #[cfg(target_os = "linux")]
    #[test]
    fn bot_check_stops_the_mix_early() {
        let f = fake(
            "bot",
            r#"  i=0
  while [ $i -lt 50 ]; do i=$((i+1)); printf 'RRID id%09d|Mix - Seed\n' $i; done"#,
        );
        std::fs::write(f.dir.join("refuse"), "").unwrap();
        let (items, done, _) = f.run(SHARE_LINK, true, quick());
        assert_eq!(items, 0);
        let DlEvent::Done { ok, failed, error, .. } = done else { unreachable!() };
        assert_eq!((ok, failed), (0, 2));
        let error = error.unwrap();
        assert!(error.contains("not a bot") && error.contains("0 of 50 songs are saved"), "{error}");
        assert_eq!(f.args("dl.txt").iter().filter(|a| *a == "RUN").count(), 2, "stopped after two refusals");
    }

    /// Songs already in the library aren't asked from YouTube again, so a
    /// Mix that was stopped can be carried on later.
    #[cfg(target_os = "linux")]
    #[test]
    fn songs_already_saved_are_skipped() {
        let f = fake("have", THREE);
        let have = |id: &str| {
            (id == "bbbbbbbbbbb").then(|| DownloadedMeta {
                id: id.into(),
                title: "Saved before".into(),
                artist: String::new(),
                duration: 0.0,
                filepath: format!("/x/{id}.m4a"),
                thumb: None,
                playlist_title: None,
            })
        };
        let mut titles = Vec::new();
        let done = std::cell::RefCell::new(None);
        run_with(
            Request { job: 1, url: SHARE_LINK, playlist: true, out_dir: &f.dir, have: Some(&have) },
            &f.tools,
            &CancelHandle::default(),
            &|ev| {
                if matches!(ev, DlEvent::Done { .. }) {
                    *done.borrow_mut() = Some(ev);
                }
            },
            &mut |m| titles.push(m.title),
            quick(),
        );
        // In Mix order, the saved one included.
        assert_eq!(titles, ["T aaaaaaaaaaa", "Saved before", "T ccccccccccc"]);
        let Some(DlEvent::Done { ok, error, .. }) = done.into_inner() else { panic!() };
        assert_eq!((ok, error), (3, None));
        let dl = f.args("dl.txt");
        assert!(!dl.iter().any(|a| a.ends_with("bbbbbbbbbbb")), "{dl:?}");
        assert_eq!(dl.iter().filter(|a| *a == "RUN").count(), 2);
    }

    /// A normal playlist (one yt-dlp run) gets yt-dlp's own pause between
    /// songs, and is stopped once the bot check refuses two in a row.
    #[cfg(target_os = "linux")]
    #[test]
    fn bot_check_stops_a_playlist_early() {
        use std::os::unix::fs::PermissionsExt;
        let f = fake("botlist", "");
        std::fs::write(
            &f.tools.ytdlp,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done > '{}/dl.txt'\nwhile true; do echo 'ERROR: [youtube] x: Sign in to confirm you’re not a bot.' >&2; sleep 0.05; done\n",
                f.dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&f.tools.ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, done, secs) = f.run("https://www.youtube.com/playlist?list=PLabcdefgh", true, Limits::default());
        assert!(secs < 10.0, "took {secs}s");
        let DlEvent::Done { error, .. } = done else { unreachable!() };
        assert!(error.unwrap().contains("0 songs are saved"));
        let dl = f.args("dl.txt");
        let at = dl.iter().position(|a| a == "--sleep-interval").expect("no pause between songs");
        assert_eq!((dl[at + 1].as_str(), dl[at + 3].as_str()), ("4", "10"));
    }

    #[test]
    fn bot_check_message_is_plain() {
        let e = friendly_error("[youtube] x: Sign in to confirm you’re not a bot. Use --cookies-from-browser");
        assert!(e.contains("not a bot") && !e.contains("private"), "{e}");
        assert!(blocked_message(3, Some(50)).contains("3 of 50 songs are saved"));
    }

    /// YouTube goes quiet halfway through the Mix: we go on with what we have
    /// once the time limit is up.
    #[cfg(target_os = "linux")]
    #[test]
    fn slow_mix_lookup_keeps_what_it_found() {
        let f = fake("slow", "  printf 'RRID aaaaaaaaaaa|NA\\nRRID bbbbbbbbbbb|NA\\n'; sleep 600");
        let limits = Limits { mix_lookup: Duration::from_secs(2), stall: STALL_LIMIT, pause: NO_PAUSE };
        let (items, done, secs) = f.run(SHARE_LINK, true, limits);
        assert!(secs < 10.0, "took {secs}s");
        assert_eq!(items, 2);
        let DlEvent::Done { error, playlist_title, .. } = done else { unreachable!() };
        assert_eq!(error, None);
        assert_eq!(playlist_title, None, "named after the first song later");
    }

    /// YouTube never answers at all: a clear error instead of spinning.
    #[cfg(target_os = "linux")]
    #[test]
    fn silent_mix_lookup_gives_an_error() {
        let f = fake("silent", "  sleep 600");
        let limits = Limits { mix_lookup: Duration::from_secs(2), stall: STALL_LIMIT, pause: NO_PAUSE };
        let (items, done, secs) = f.run(SHARE_LINK, true, limits);
        assert!(secs < 10.0, "took {secs}s");
        assert_eq!(items, 0);
        let DlEvent::Done { error, cancelled, .. } = done else { unreachable!() };
        assert!(!cancelled);
        assert!(error.unwrap().contains("didn't list"));
        assert!(f.args("dl.txt").is_empty(), "nothing to download");
    }

    /// "Just this song" on a Mix link skips the lookup.
    #[cfg(target_os = "linux")]
    #[test]
    fn just_this_song_from_a_mix() {
        let f = fake("single", "  exit 1");
        let (items, _, _) = f.run(SHARE_LINK, false, quick());
        assert_eq!(items, 1);
        assert!(f.args("list.txt").is_empty());
        assert_eq!(f.args("dl.txt").last().unwrap(), "https://www.youtube.com/watch?v=_e2zsZGYQ_g");
    }

    /// A song title in the Windows code page (not UTF-8) used to stop us
    /// reading yt-dlp's output, so its next write failed with Errno 22.
    #[cfg(target_os = "linux")]
    #[test]
    fn odd_bytes_in_output_dont_break_the_download() {
        use std::os::unix::fs::PermissionsExt;
        let f = fake("bytes", "");
        std::fs::write(
            &f.tools.ytdlp,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done > '{}/dl.txt'\nprintf 'RRPROG|NA|NA|10|100|NA|song\\222s \\226 x\\r\\n'\nsleep 0.3\nprintf 'RRDONE {{\"id\":\"dQw4w9WgXcQ\",\"title\":\"A\",\"filepath\":\"/x/a.m4a\"}}\\n' || exit 22\n",
                f.dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&f.tools.ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (items, done, _) = f.run("https://youtu.be/dQw4w9WgXcQ", false, quick());
        let DlEvent::Done { error, .. } = done else { unreachable!() };
        assert_eq!((items, error), (1, None));
        let args = f.args("dl.txt");
        let i = args.iter().position(|a| a == "--encoding").expect("--encoding");
        assert_eq!(args[i + 1], "utf-8");
    }

    /// A download where yt-dlp hangs without a word is stopped.
    #[cfg(target_os = "linux")]
    #[test]
    fn stuck_download_is_stopped() {
        use std::os::unix::fs::PermissionsExt;
        let f = fake("stuck", "");
        std::fs::write(&f.tools.ytdlp, "#!/bin/sh\necho '[youtube] Extracting URL'\nsleep 600\n").unwrap();
        std::fs::set_permissions(&f.tools.ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let limits = Limits { mix_lookup: MIX_LOOKUP_LIMIT, stall: Duration::from_secs(2), pause: NO_PAUSE };
        let (items, done, secs) = f.run("https://youtu.be/dQw4w9WgXcQ", false, limits);
        assert!(secs < 10.0, "took {secs}s");
        assert_eq!(items, 0);
        let DlEvent::Done { error, .. } = done else { unreachable!() };
        let error = error.unwrap();
        assert!(error.contains("stopped answering"), "{error}");
        assert!(error.contains("Last thing yt-dlp said: [youtube] Extracting URL"), "{error}");
    }

    /// A failed download sends what yt-dlp printed (stderr included), just
    /// before Done, so the app can show it under "Details".
    #[cfg(target_os = "linux")]
    #[test]
    fn failure_comes_with_what_ytdlp_said() {
        use std::os::unix::fs::PermissionsExt;
        let f = fake("said", "");
        std::fs::write(
            &f.tools.ytdlp,
            "#!/bin/sh\necho '[youtube] Extracting URL'\necho 'RRPROG|1|1|5|10|NA|Song'\necho 'WARNING: something odd' >&2\necho 'ERROR: Unable to download video: [Errno 22] Invalid argument' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&f.tools.ytdlp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let events = std::cell::RefCell::new(Vec::new());
        run_with(
            Request { job: 7, url: "https://youtu.be/dQw4w9WgXcQ", playlist: false, out_dir: &f.dir, have: None },
            &f.tools,
            &CancelHandle::default(),
            &|ev| events.borrow_mut().push(ev),
            &mut |_| {},
            quick(),
        );
        let events = events.into_inner();
        let n = events.len();
        let DlEvent::Log { job, text } = &events[n - 2] else { panic!("no Log before Done: {events:?}") };
        assert_eq!(*job, 7);
        assert!(text.contains("[youtube] Extracting URL"), "{text}");
        assert!(text.contains("WARNING: something odd"), "{text}");
        assert!(text.contains("ERROR: Unable to download video: [Errno 22] Invalid argument"), "{text}");
        assert!(!text.contains("RRPROG"), "{text}");
        let DlEvent::Done { error, .. } = &events[n - 1] else { unreachable!() };
        assert!(error.as_deref().unwrap().contains("Errno 22"));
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
                Request { job: 1, url: "https://example.com", playlist: false, out_dir: &out_dir, have: None },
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
