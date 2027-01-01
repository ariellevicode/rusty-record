//! Downloads for platforms where yt-dlp can't run as a separate program
//! (Android). A platform [`Resolver`] turns a link into direct audio stream
//! URLs (on Android: NewPipe Extractor, in Kotlin); this module does the rest
//! in Rust: the HTTP download with progress and cancelling, the cover image,
//! and the library metadata. It reports the same [`DlEvent`]s as the yt-dlp
//! path, so the UI doesn't care which one ran.

use crate::downloader::{blocked_message, friendly_error, is_bot_check, wait_between_songs, CancelHandle, DlEvent, Request, Said, BOT_REFUSALS_TO_STOP, SONG_PAUSE};
use crate::models::DownloadedMeta;
use crate::tools::header;
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// One video found behind a link.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub url: String,
    #[serde(default)]
    pub title: String,
}

/// What a link points to: one video, or every video of a playlist.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    /// Set for playlists.
    pub title: Option<String>,
    pub entries: Vec<Entry>,
}

/// A downloadable audio stream for one video.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub duration: f64,
    pub audio_url: String,
    /// File extension, e.g. "m4a".
    pub ext: String,
    /// Extra HTTP headers the stream URL needs (e.g. a matching User-Agent).
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub thumb_url: Option<String>,
    /// Size in bytes if the extractor knows it.
    pub content_length: Option<u64>,
}

/// Turns links into streams. Implemented per platform.
pub trait Resolver {
    /// `limit`: stop after this many songs (set for Mixes, which never end).
    /// `job`: the download it's for, so the app's Cancel can stop the lookup.
    fn list(&self, url: &str, playlist: bool, limit: Option<u32>, job: u64) -> Result<Listing>;
    fn stream(&self, url: &str) -> Result<Stream>;
}

/// YouTube throttles big single requests, so download in pieces this big.
const CHUNK: u64 = 10 * 1024 * 1024;

/// Run a download to completion. Blocking — call from a worker thread.
pub fn run(
    req: Request,
    resolver: &dyn Resolver,
    cancel: &CancelHandle,
    on_event: &dyn Fn(DlEvent),
    on_item: &mut dyn FnMut(DownloadedMeta),
) {
    run_with(req, resolver, cancel, on_event, on_item, SONG_PAUSE)
}

/// [`run`] with the pause between songs of a list given, so tests can skip it.
pub fn run_with(
    req: Request,
    resolver: &dyn Resolver,
    cancel: &CancelHandle,
    on_event: &dyn Fn(DlEvent),
    on_item: &mut dyn FnMut(DownloadedMeta),
    pause: (Duration, Duration),
) {
    let job = req.job;
    let done = |ok, failed, error: Option<String>, playlist_title: Option<String>| {
        on_event(DlEvent::Done { job, ok, failed, cancelled: cancel.is_cancelled(), error, playlist_title })
    };
    if let Err(e) = fs::create_dir_all(req.out_dir) {
        return done(0, 0, Some(format!("Can't create folder: {e}")), None);
    }

    // Same link handling as the yt-dlp path: no tracking junk, "Just this
    // song" means the song, and a Mix (endless) stops at a batch of songs.
    let link = crate::links::prepare(req.url, req.playlist);
    let is_mix = link.kind == crate::links::LinkKind::Mix && link.playlist;
    let limit = is_mix.then_some(crate::links::MIX_BATCH);
    on_event(DlEvent::Status {
        job,
        msg: if is_mix { "Reading the Mix (this can take up to a minute)…" } else { "Looking up the link…" }.into(),
    });
    let mut listing = match resolver.list(&link.url, link.playlist, limit, job) {
        Ok(l) => l,
        // Cancel stops the lookup, which then fails: that's no error.
        Err(_) if cancel.is_cancelled() => return done(0, 0, None, None),
        Err(e) => {
            let e = format!("{e:#}");
            let mut said = Said::default();
            said.note(&format!("Looking up {}: {e}", link.url));
            said.send(job, on_event);
            return done(0, 0, Some(friendly_error(&e)), None);
        }
    };
    // A Mix repeats songs; keep each once, and never more than asked for.
    let mut seen = std::collections::HashSet::new();
    listing.entries.retain(|e| seen.insert(e.url.clone()));
    if let Some(n) = limit {
        listing.entries.truncate(n as usize);
    }
    if listing.entries.is_empty() {
        return done(0, 0, Some("Nothing to download at that link.".into()), listing.title);
    }

    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        // Per read, not for the whole song: slow connections are fine.
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .new_agent();
    let count = listing.entries.len() as u32;
    let (mut ok, mut failed) = (0u32, 0u32);
    let mut last_error: Option<String> = None;
    // Same pacing as the yt-dlp path: a pause between songs, and stop once
    // YouTube's "not a bot" check refuses two in a row.
    let mut refused_in_a_row = 0u32;
    let mut blocked = false;
    let mut asked_youtube = false;
    // Each song's own error, as YouTube gave it, for the job's Details.
    let mut said = Said::default();

    for (i, entry) in listing.entries.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let index = i as u32 + 1;
        // Already in the library: use it and don't ask YouTube again.
        let video = crate::links::parse(&entry.url).and_then(|l| l.video);
        if let Some(meta) = video.as_deref().zip(req.have).and_then(|(id, have)| have(id)) {
            let title = meta.title.clone();
            on_item(meta);
            ok += 1;
            on_event(DlEvent::Item { job, title });
            continue;
        }
        if asked_youtube && count > 1 {
            let waited = wait_between_songs(pause, cancel, &|left| {
                on_event(DlEvent::Status { job, msg: format!("Song {index} of {count} starts in {left} s (a short pause between songs keeps YouTube from blocking the download)") })
            });
            if !waited {
                break;
            }
        }
        asked_youtube = true;
        on_event(DlEvent::Progress { job, title: entry.title.clone(), index, count, percent: 0.0 });
        let res = resolver.stream(&entry.url).and_then(|s| {
            let mut last_emit = Instant::now();
            let path = fetch_audio(&agent, &s, req.out_dir, cancel, &mut |f| {
                if last_emit.elapsed() >= Duration::from_millis(150) {
                    last_emit = Instant::now();
                    on_event(DlEvent::Progress { job, title: s.title.clone(), index, count, percent: f * 100.0 });
                }
            })?;
            let thumb = s.thumb_url.as_deref().and_then(|u| fetch_thumb(&agent, u, req.out_dir, &s.id).ok());
            Ok((s, path, thumb))
        });
        match res {
            Ok((s, path, thumb)) => {
                let title = s.title.clone();
                on_item(DownloadedMeta {
                    id: s.id,
                    title: s.title,
                    artist: s.artist.trim_end_matches(" - Topic").to_string(),
                    duration: s.duration,
                    filepath: path,
                    thumb,
                    playlist_title: listing.title.clone(),
                });
                ok += 1;
                refused_in_a_row = 0;
                on_event(DlEvent::Item { job, title });
            }
            Err(_) if cancel.is_cancelled() => break,
            Err(e) => {
                failed += 1;
                let e = format!("{e:#}");
                let name = if entry.title.is_empty() { &entry.url } else { &entry.title };
                said.note(&format!("Song {index} of {count} ({name}): {e}"));
                last_error = Some(friendly_error(&e));
                if is_bot_check(&e) {
                    refused_in_a_row += 1;
                    if count > 1 && refused_in_a_row >= BOT_REFUSALS_TO_STOP {
                        blocked = true;
                        break;
                    }
                } else {
                    refused_in_a_row = 0;
                }
            }
        }
    }
    if !cancel.is_cancelled() {
        said.send(job, on_event);
    }
    let error = if cancel.is_cancelled() {
        None
    } else if blocked {
        Some(blocked_message(ok, Some(count)))
    } else if ok == 0 {
        last_error
    } else {
        None
    };
    done(ok, failed, error, listing.title)
}

/// Download the audio to `<out_dir>/<id>.<ext>`, skipping it if it's already
/// there. Returns the file path.
fn fetch_audio(
    agent: &ureq::Agent,
    s: &Stream,
    out_dir: &Path,
    cancel: &CancelHandle,
    progress: &mut dyn FnMut(f32),
) -> Result<String> {
    let ext = if s.ext.is_empty() { "m4a" } else { s.ext.as_str() };
    let dest = out_dir.join(format!("{}.{ext}", safe_name(&s.id)));
    if dest.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        progress(1.0);
        return Ok(dest.to_string_lossy().into());
    }
    let tmp = dest.with_extension(format!("{ext}.part"));
    let res = download_ranged(agent, &s.audio_url, &s.headers, s.content_length, &tmp, cancel, progress);
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &dest).context("saving the song")?;
    Ok(dest.to_string_lossy().into())
}

/// GET `url` into `dest` in [`CHUNK`]-sized `Range` requests.
pub fn download_ranged(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    known_total: Option<u64>,
    dest: &Path,
    cancel: &CancelHandle,
    progress: &mut dyn FnMut(f32),
) -> Result<()> {
    let mut file = fs::File::create(dest)?;
    let mut done: u64 = 0;
    let mut total = known_total.filter(|t| *t > 0);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        let end = done + CHUNK - 1;
        let mut r = agent.get(url).header("Range", format!("bytes={done}-{end}"));
        for (k, v) in headers {
            r = r.header(k.as_str(), v.as_str());
        }
        let resp = match r.call() {
            Ok(resp) => resp,
            // Asked for bytes past the end: we already have everything.
            Err(ureq::Error::StatusCode(416)) if done > 0 => break,
            Err(ureq::Error::StatusCode(code)) => return Err(anyhow!("the server refused the download (HTTP {code})")),
            Err(e) => return Err(anyhow!("network error: {e}")),
        };
        let whole_file = resp.status().as_u16() == 200; // server ignored Range
        if let Some(t) = header(&resp, "content-range").and_then(parse_content_range_total) {
            total = Some(t);
        } else if whole_file {
            total = header(&resp, "content-length").and_then(|v| v.parse().ok()).or(total);
        }
        let mut reader = resp.into_body().into_reader();
        let mut got: u64 = 0;
        loop {
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            got += n as u64;
            done += n as u64;
            if let Some(t) = total {
                progress((done as f32 / t as f32).min(1.0));
            }
        }
        let finished = match total {
            _ if whole_file || got == 0 => true,
            Some(t) => done >= t,
            None => got < CHUNK,
        };
        if finished {
            break;
        }
    }
    file.flush()?;
    if done == 0 {
        bail!("the download was empty");
    }
    if let Some(t) = total {
        if done < t {
            bail!("the download stopped early ({done} of {t} bytes)");
        }
    }
    progress(1.0);
    Ok(())
}

/// `bytes 0-99/1234` → 1234
fn parse_content_range_total(v: &str) -> Option<u64> {
    v.rsplit('/').next()?.trim().parse().ok()
}

fn fetch_thumb(agent: &ureq::Agent, url: &str, out_dir: &Path, id: &str) -> Result<String> {
    let resp = agent.get(url).call().map_err(|e| anyhow!("{e}"))?;
    let ext = match resp.body().mime_type() {
        Some("image/webp") => "webp",
        Some("image/png") => "png",
        _ => "jpg",
    };
    let mut bytes = Vec::new();
    resp.into_body().into_reader().take(8 * 1024 * 1024).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        bail!("empty image");
    }
    let path = out_dir.join(format!("{}.{ext}", safe_name(id)));
    fs::write(&path, bytes)?;
    Ok(path.to_string_lossy().into())
}

/// Video ids are `[A-Za-z0-9_-]`, but never trust them as file names.
fn safe_name(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// Tiny HTTP server that serves `body` honouring `Range: bytes=a-b`.
    fn serve(body: Vec<u8>) -> (String, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let mut requests = 0;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                if first.starts_with("GET /quit") {
                    break;
                }
                loop {
                    let mut l = String::new();
                    reader.read_line(&mut l).unwrap();
                    if l.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = l.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = v.trim().split_once('-').unwrap();
                        range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                    }
                }
                requests += 1;
                let (a, b) = range.unwrap();
                if a >= body.len() {
                    write!(stream, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n").unwrap();
                    continue;
                }
                let b = b.min(body.len() - 1);
                let part = &body[a..=b];
                write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nContent-Type: audio/mp4\r\n\r\n",
                    body.len(),
                    part.len()
                )
                .unwrap();
                stream.write_all(part).unwrap();
            }
            requests
        });
        (format!("http://{addr}"), h)
    }

    struct Fake(String);
    impl Resolver for Fake {
        fn list(&self, url: &str, _playlist: bool, _limit: Option<u32>, _job: u64) -> Result<Listing> {
            Ok(Listing {
                title: Some("Mix".into()),
                entries: vec![Entry { url: url.into(), title: "Song".into() }, Entry { url: "bad".into(), title: "Gone".into() }],
            })
        }
        fn stream(&self, url: &str) -> Result<Stream> {
            if url == "bad" {
                bail!("Video unavailable");
            }
            Ok(Stream {
                id: "abc-_1".into(),
                title: "Song".into(),
                artist: "Band - Topic".into(),
                duration: 3.0,
                audio_url: format!("{}/audio", self.0),
                ext: "m4a".into(),
                headers: vec![("User-Agent".into(), "test".into())],
                thumb_url: None,
                content_length: None,
            })
        }
    }

    #[test]
    fn downloads_in_chunks_and_reports() {
        // 2.5 chunks, so three ranged requests.
        let body: Vec<u8> = (0..(CHUNK * 5 / 2)).map(|i| (i % 251) as u8).collect();
        let (base, server) = serve(body.clone());
        let dir = std::env::temp_dir().join(format!("rr-direct-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let events = Mutex::new(Vec::new());
        let mut items = Vec::new();
        run_with(
            Request { job: 7, url: "https://youtube.com/playlist?list=PLx", playlist: true, out_dir: &dir, have: None },
            &Fake(base.clone()),
            &CancelHandle::default(),
            &|e| events.lock().unwrap().push(e),
            &mut |m| items.push(m),
            (Duration::ZERO, Duration::ZERO),
        );
        let _ = ureq::get(&format!("{base}/quit")).call();
        assert_eq!(server.join().unwrap(), 3);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].artist, "Band");
        assert_eq!(items[0].playlist_title.as_deref(), Some("Mix"));
        assert_eq!(fs::read(&items[0].filepath).unwrap(), body);
        let events = events.into_inner().unwrap();
        match events.last().unwrap() {
            DlEvent::Done { ok, failed, error, .. } => assert_eq!((*ok, *failed, error.is_none()), (1, 1, true)),
            e => panic!("unexpected {e:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Records what `list` was asked, and returns an endless-looking Mix.
    #[derive(Default)]
    struct Lister(Mutex<Vec<(String, bool, Option<u32>)>>);
    impl Resolver for Lister {
        fn list(&self, url: &str, playlist: bool, limit: Option<u32>, _job: u64) -> Result<Listing> {
            self.0.lock().unwrap().push((url.into(), playlist, limit));
            // 80 songs, each twice, like a Mix that repeats itself.
            let entries = (0..160)
                .map(|i| Entry { url: format!("https://www.youtube.com/watch?v=song{:05}", i % 80), title: String::new() })
                .collect();
            Ok(Listing { title: Some("Mix - Seed".into()), entries })
        }
        fn stream(&self, _url: &str) -> Result<Stream> {
            bail!("offline")
        }
    }

    const SHARE_LINK: &str = "https://youtube.com/playlist?list=RD_e2zsZGYQ_g&playnext=1&si=bei-VhAwlzO-i2pv";

    fn run_lister(url: &str, playlist: bool) -> (Lister, Vec<DlEvent>) {
        let dir = std::env::temp_dir().join(format!("rr-direct-mix-{}", std::process::id()));
        let lister = Lister::default();
        let events = Mutex::new(Vec::new());
        run_with(
            Request { job: 1, url, playlist, out_dir: &dir, have: None },
            &lister,
            &CancelHandle::default(),
            &|e| events.lock().unwrap().push(e),
            &mut |_| {},
            (Duration::ZERO, Duration::ZERO),
        );
        let _ = fs::remove_dir_all(&dir);
        (lister, events.into_inner().unwrap())
    }

    #[test]
    fn mix_is_cleaned_and_capped() {
        let (lister, events) = run_lister(SHARE_LINK, true);
        let asked = lister.0.into_inner().unwrap();
        assert_eq!(asked, vec![("https://www.youtube.com/watch?v=_e2zsZGYQ_g&list=RD_e2zsZGYQ_g".into(), true, Some(50))]);
        // 50 different songs tried, none twice.
        let tried: Vec<_> = events.iter().filter_map(|e| match e {
            DlEvent::Progress { index, count, .. } => Some((*index, *count)),
            _ => None,
        }).collect();
        assert_eq!(tried.len(), 50);
        assert!(tried.iter().all(|&(_, c)| c == 50));
    }

    #[test]
    fn just_this_song_from_a_mix() {
        let (lister, _) = run_lister(SHARE_LINK, false);
        let asked = lister.0.into_inner().unwrap();
        assert_eq!(asked, vec![("https://www.youtube.com/watch?v=_e2zsZGYQ_g".into(), false, None)]);
    }

    /// YouTube's "not a bot" refusal, as Android reports it.
    struct Refuses(Mutex<u32>);
    impl Resolver for Refuses {
        fn list(&self, _url: &str, _playlist: bool, _limit: Option<u32>, _job: u64) -> Result<Listing> {
            let entries = (0..50).map(|i| Entry { url: format!("https://www.youtube.com/watch?v=song{i:07}"), title: String::new() }).collect();
            Ok(Listing { title: None, entries })
        }
        fn stream(&self, _url: &str) -> Result<Stream> {
            *self.0.lock().unwrap() += 1;
            bail!("SignInConfirmNotBotException: Sign in to confirm that you're not a bot")
        }
    }

    #[test]
    fn bot_check_stops_the_mix_early() {
        let dir = std::env::temp_dir().join(format!("rr-direct-bot-{}", std::process::id()));
        let refuses = Refuses(Mutex::new(0));
        let events = Mutex::new(Vec::new());
        // The first song is in the library already and isn't asked for.
        let have = |id: &str| {
            (id == "song0000000").then(|| DownloadedMeta {
                id: id.into(),
                title: "Saved".into(),
                artist: String::new(),
                duration: 0.0,
                filepath: "/x.m4a".into(),
                thumb: None,
                playlist_title: None,
            })
        };
        let mut items = 0;
        run_with(
            Request { job: 1, url: SHARE_LINK, playlist: true, out_dir: &dir, have: Some(&have) },
            &refuses,
            &CancelHandle::default(),
            &|e| events.lock().unwrap().push(e),
            &mut |_| items += 1,
            (Duration::ZERO, Duration::ZERO),
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(*refuses.0.lock().unwrap(), 2, "stopped after two refusals");
        assert_eq!(items, 1);
        let events = events.into_inner().unwrap();
        match events.last().unwrap() {
            DlEvent::Done { ok, error, .. } => {
                assert_eq!(*ok, 1);
                let e = error.as_deref().unwrap();
                assert!(e.contains("not a bot") && e.contains("1 of 50 songs are saved"), "{e}");
            }
            e => panic!("unexpected {e:?}"),
        }
        // Details shows YouTube's own words for each refused song.
        let DlEvent::Log { job: 1, text } = &events[events.len() - 2] else { panic!("no Log before Done: {events:?}") };
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].starts_with("Song 2 of 50 (https://www.youtube.com/watch?v=song0000001): SignInConfirmNotBotException"), "{text}");
        assert!(lines[1].starts_with("Song 3 of 50 "), "{text}");
    }

    struct LookupFails;
    impl Resolver for LookupFails {
        fn list(&self, _url: &str, _playlist: bool, _limit: Option<u32>, _job: u64) -> Result<Listing> {
            bail!("ReCaptchaException: YouTube is asking for a captcha")
        }
        fn stream(&self, _url: &str) -> Result<Stream> {
            unreachable!()
        }
    }

    /// A failed lookup keeps its original error for Details too.
    #[test]
    fn failed_lookup_has_details() {
        let dir = std::env::temp_dir().join(format!("rr-direct-lookup-{}", std::process::id()));
        let events = Mutex::new(Vec::new());
        run_with(
            Request { job: 3, url: SHARE_LINK, playlist: true, out_dir: &dir, have: None },
            &LookupFails,
            &CancelHandle::default(),
            &|e| events.lock().unwrap().push(e),
            &mut |_| {},
            (Duration::ZERO, Duration::ZERO),
        );
        let _ = fs::remove_dir_all(&dir);
        let events = events.into_inner().unwrap();
        let n = events.len();
        let DlEvent::Log { job: 3, text } = &events[n - 2] else { panic!("no Log before Done: {events:?}") };
        assert!(text.starts_with("Looking up https://") && text.contains("ReCaptchaException"), "{text}");
        assert!(matches!(&events[n - 1], DlEvent::Done { ok: 0, error: Some(_), .. }));
    }

    /// Cancel pressed while the link is looked up: the lookup is told which
    /// download it is, fails when stopped, and that ends as cancelled.
    struct CancelledLookup<'a>(&'a CancelHandle, Mutex<Option<u64>>);
    impl Resolver for CancelledLookup<'_> {
        fn list(&self, _url: &str, _playlist: bool, _limit: Option<u32>, job: u64) -> Result<Listing> {
            *self.1.lock().unwrap() = Some(job);
            self.0.cancel();
            bail!("Cancelled")
        }
        fn stream(&self, _url: &str) -> Result<Stream> {
            unreachable!()
        }
    }

    #[test]
    fn cancel_during_the_lookup() {
        let dir = std::env::temp_dir().join(format!("rr-direct-cancel-{}", std::process::id()));
        let cancel = CancelHandle::default();
        let lookup = CancelledLookup(&cancel, Mutex::new(None));
        let events = Mutex::new(Vec::new());
        run_with(
            Request { job: 9, url: SHARE_LINK, playlist: true, out_dir: &dir, have: None },
            &lookup,
            &cancel,
            &|e| events.lock().unwrap().push(e),
            &mut |_| {},
            (Duration::ZERO, Duration::ZERO),
        );
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(*lookup.1.lock().unwrap(), Some(9));
        let events = events.into_inner().unwrap();
        assert!(matches!(&events[0], DlEvent::Status { msg, .. } if msg.contains("up to a minute")), "{events:?}");
        match events.last().unwrap() {
            DlEvent::Done { cancelled, error, .. } => assert_eq!((*cancelled, error.as_deref()), (true, None)),
            e => panic!("unexpected {e:?}"),
        }
    }

    #[test]
    fn content_range() {
        assert_eq!(parse_content_range_total("bytes 0-99/1234"), Some(1234));
        assert_eq!(parse_content_range_total("bytes 0-99/*"), None);
        assert_eq!(safe_name("a/../b"), "a____b");
    }
}
