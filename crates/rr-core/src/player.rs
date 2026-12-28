//! Audio engine. Runs on its own thread, completely independent of any UI.
//!
//! The UI (if there is one) sends [`Cmd`]s and receives [`PlayerState`]
//! snapshots through a callback. When nothing is playing for a while the
//! audio device is released so the app idles at ~0% CPU.
//!
//! Transitions between songs:
//! - Gapless: a few seconds before a song ends, the next one is decoded and
//!   queued on the same sink, so rodio plays them back to back with no gap.
//! - Crossfade (optional): the next song starts on a second sink, fading in
//!   while the current one fades out. Only one extra decoder is ever open, and
//!   only near the end of a song, to keep memory low.

use crate::decode::FileSource;
use crate::models::Song;
use crate::session::Restored;
use crate::track::{Track, TrackCtl};
use crate::util::Rng;
use rodio::source::SamplesConverter;
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

impl Repeat {
    pub fn parse(s: &str) -> Repeat {
        match s {
            "all" => Repeat::All,
            "one" => Repeat::One,
            _ => Repeat::Off,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Repeat::Off => "off",
            Repeat::All => "all",
            Repeat::One => "one",
        }
    }
    /// The number the UI, the Windows overlay and Android use: 0 off,
    /// 1 repeat all, 2 repeat one (loop the current song).
    pub fn from_index(i: i64) -> Repeat {
        match i {
            1 => Repeat::All,
            2 => Repeat::One,
            _ => Repeat::Off,
        }
    }
    pub fn index(&self) -> i64 {
        match self {
            Repeat::Off => 0,
            Repeat::All => 1,
            Repeat::One => 2,
        }
    }
    /// What one press of the repeat button switches to, like most music
    /// players: off → repeat all → repeat one → off.
    pub fn cycle(&self) -> Repeat {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlayerState {
    pub current: Option<Song>,
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub volume: f32,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// The queue in play order.
    pub queue: Vec<Song>,
    /// For each entry of `queue`, its place in the original (unshuffled) list.
    /// Only for saving the session; the UI doesn't need it.
    #[serde(skip)]
    pub order: Vec<usize>,
    /// Index of `current` inside `queue`.
    pub index: usize,
    pub error: Option<String>,
    /// Bumped whenever the queue itself changes, so UIs can skip re-rendering it.
    pub queue_version: u64,
}

pub enum Cmd {
    /// Replace the queue and start playing at `start`.
    Load(Vec<Song>, usize),
    /// Show the queue, song and spot from last time, paused. Ignored if
    /// something was already played.
    Restore(Restored),
    /// Insert a song to play right after the current one.
    PlayNext(Song),
    /// Append to the end of the queue.
    Enqueue(Vec<Song>),
    Toggle,
    Play,
    Pause,
    Next,
    Prev,
    /// Jump to an index of the play-order queue.
    Jump(usize),
    Seek(f64),
    Volume(f32),
    Shuffle(bool),
    Repeat(Repeat),
    Stop,
    /// Remove a song (e.g. deleted from the library) from the queue.
    Forget(i64),
    /// Crossfade length in seconds between songs; 0 = off (gapless).
    Crossfade(f32),
}

/// Handle to the audio thread. Cheap to clone.
#[derive(Clone)]
pub struct Player {
    tx: Sender<Cmd>,
    state: Arc<Mutex<PlayerState>>,
}

impl Player {
    /// Start the audio thread. `on_change` is called (from the audio thread)
    /// whenever the state changes, and ~4×/s while playing.
    pub fn spawn<F>(volume: f32, shuffle: bool, repeat: Repeat, on_change: F) -> Player
    where
        F: Fn(&PlayerState) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Cmd>();
        let state = Arc::new(Mutex::new(PlayerState { volume, shuffle, repeat, ..Default::default() }));
        let shared = state.clone();
        thread::Builder::new()
            .name("rr-audio".into())
            .spawn(move || {
                let mut eng = Engine::new(volume, shuffle, repeat);
                loop {
                    let timeout = if eng.is_playing() { Duration::from_millis(250) } else { Duration::from_secs(5) };
                    let mut changed = match rx.recv_timeout(timeout) {
                        Ok(cmd) => {
                            guarded(&mut eng, |e| e.handle(cmd));
                            // Drain anything else queued up so bursts (e.g. seek drags) are cheap.
                            while let Ok(cmd) = rx.try_recv() {
                                guarded(&mut eng, |e| e.handle(cmd));
                            }
                            true
                        }
                        Err(RecvTimeoutError::Timeout) => false,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    changed |= guarded(&mut eng, |e| e.tick()).unwrap_or(true);
                    if changed || eng.is_playing() {
                        let snap = eng.snapshot();
                        if let Ok(mut s) = shared.lock() {
                            *s = snap.clone();
                        }
                        on_change(&snap);
                    }
                }
            })
            .expect("spawn audio thread");
        Player { tx, state }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn state(&self) -> PlayerState {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

/// Run engine code so that a bug (a panic) stops the current song with an
/// error message instead of killing the audio thread or the whole app.
fn guarded<T>(eng: &mut Engine, f: impl FnOnce(&mut Engine) -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut *eng))) {
        Ok(v) => Some(v),
        Err(_) => {
            eng.sink = None;
            eng.ctl = None;
            eng.clear_transition();
            eng.playing = false;
            eng.error = Some("Something went wrong playing this song.".into());
            None
        }
    }
}

/// Release the audio device after this long without playback.
const IDLE_RELEASE: Duration = Duration::from_secs(60);

/// Open the next song's decoder this long before the current one ends
/// (plus the crossfade length). Generous next to the 250 ms tick.
const PRELOAD_LEAD: f64 = 8.0;

/// When restoring, how long to look for a song whose file is still there
/// (checking a disconnected network drive can take seconds per file).
const RESTORE_SEARCH: Duration = Duration::from_secs(2);

/// Longest crossfade the engine accepts, in seconds.
pub const MAX_CROSSFADE: f32 = 12.0;

type Decoded = SamplesConverter<FileSource, f32>;

/// What plays after the current song when it ends on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoNext {
    /// Repeat-one: the same song again.
    Same,
    /// The song at this index of the current play order.
    At(usize),
    /// Wrap around with a fresh shuffle (repeat-all + shuffle).
    Reshuffle,
}

/// Pure queue rule shared by preloading and the end-of-song fallback.
fn auto_next(len: usize, cursor: usize, repeat: Repeat, shuffle: bool) -> Option<AutoNext> {
    if len == 0 {
        return None;
    }
    if repeat == Repeat::One {
        return Some(AutoNext::Same);
    }
    if cursor + 1 < len {
        return Some(AutoNext::At(cursor + 1));
    }
    match (repeat, shuffle) {
        (Repeat::All, true) => Some(AutoNext::Reshuffle),
        (Repeat::All, false) => Some(AutoNext::At(0)),
        _ => None,
    }
}

/// Whether the song after this one fades in over its end. Never when looping
/// the same song (repeat one): that restarts seamlessly instead. A crossfade
/// also needs both lengths to time it.
fn use_crossfade(crossfade: f64, next: AutoNext, current_len: f64, next_len: f64) -> bool {
    crossfade > 0.0 && next != AutoNext::Same && current_len > 0.0 && next_len > 0.0
}

/// A fresh shuffled play order of `n` tracks. When `avoid_first` is given and
/// there's a choice, that track isn't put first (no same song twice in a row
/// when a shuffled queue wraps around).
fn reshuffled(rng: &mut Rng, n: usize, avoid_first: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    rng.shuffle(&mut order);
    if n > 1 && avoid_first.is_some() && order.first().copied() == avoid_first {
        let j = 1 + (rng.next_u64() % (n as u64 - 1)) as usize;
        order.swap(0, j);
    }
    order
}

/// The next song, opened ahead of time.
struct Upcoming {
    /// Its index in the play order (after `new_order` is applied).
    cursor: usize,
    /// Play order to switch to when it starts (wrap-around reshuffle).
    new_order: Option<Vec<usize>>,
    song_id: i64,
    duration: f64,
    ctl: Arc<TrackCtl>,
    /// Crossfade: the decoder waits here until the fade starts.
    /// Gapless: `None`, it's already queued on the current sink.
    held: Option<Decoded>,
}

struct Engine {
    stream: Option<(OutputStream, OutputStreamHandle)>,
    sink: Option<Sink>,
    /// Control block of the track playing on `sink`.
    ctl: Option<Arc<TrackCtl>>,
    /// The previous song, still fading out during a crossfade.
    fading: Option<Sink>,
    upcoming: Option<Upcoming>,
    /// The next song couldn't be opened; don't retry until something changes.
    preload_failed: bool,
    crossfade: f64,
    tracks: Vec<Song>,
    /// Play order: indexes into `tracks`.
    order: Vec<usize>,
    cursor: usize,
    playing: bool,
    /// Position to resume from when the sink had to be rebuilt.
    resume_at: f64,
    duration: f64,
    volume: f32,
    shuffle: bool,
    repeat: Repeat,
    rng: Rng,
    idle_since: Option<Instant>,
    error: Option<String>,
    queue_version: u64,
}

impl Engine {
    fn new(volume: f32, shuffle: bool, repeat: Repeat) -> Self {
        Engine {
            stream: None,
            sink: None,
            ctl: None,
            fading: None,
            upcoming: None,
            preload_failed: false,
            crossfade: 0.0,
            tracks: vec![],
            order: vec![],
            cursor: 0,
            playing: false,
            resume_at: 0.0,
            duration: 0.0,
            volume,
            shuffle,
            repeat,
            rng: Rng::new(),
            idle_since: None,
            error: None,
            queue_version: 0,
        }
    }

    fn is_playing(&self) -> bool {
        self.playing
    }

    fn current(&self) -> Option<&Song> {
        self.order.get(self.cursor).and_then(|i| self.tracks.get(*i))
    }

    fn position(&self) -> f64 {
        match &self.sink {
            Some(s) => s.get_pos().as_secs_f64(),
            None => self.resume_at,
        }
    }

    fn snapshot(&self) -> PlayerState {
        PlayerState {
            current: self.current().cloned(),
            playing: self.playing,
            position: self.position(),
            duration: self.duration,
            volume: self.volume,
            shuffle: self.shuffle,
            repeat: self.repeat,
            queue: self.order.iter().filter_map(|i| self.tracks.get(*i).cloned()).collect(),
            order: self.order.clone(),
            index: self.cursor,
            error: self.error.clone(),
            queue_version: self.queue_version,
        }
    }

    fn rebuild_order(&mut self) {
        let cur = self.order.get(self.cursor).copied();
        self.order = (0..self.tracks.len()).collect();
        if self.shuffle {
            self.rng.shuffle(&mut self.order);
            // Keep the current song at the front so shuffling doesn't interrupt it.
            if let Some(c) = cur {
                if let Some(p) = self.order.iter().position(|i| *i == c) {
                    self.order.swap(0, p);
                }
            }
            self.cursor = 0;
        } else {
            self.cursor = cur.unwrap_or(0);
        }
        self.queue_version += 1;
    }

    fn ensure_stream(&mut self) -> Result<&OutputStreamHandle, String> {
        if self.stream.is_none() {
            let s = OutputStream::try_default().map_err(|e| format!("No audio output device: {e}"))?;
            self.stream = Some(s);
        }
        Ok(&self.stream.as_ref().unwrap().1)
    }

    /// Open a song's decoder. Returns the source and the best known length.
    fn open(song: &Song) -> Result<(Decoded, f64), String> {
        std::fs::metadata(&song.path).map_err(|e| format!("Can't open \"{}\": {e}", song.title))?;
        // Our own decoder: rodio's `Decoder::new` panics on every .m4a (see decode.rs).
        let source = FileSource::open(Path::new(&song.path)).map_err(|e| format!("Can't play \"{}\": {e}", song.title))?;
        // Prefer the length yt-dlp reported (exact); fall back to the decoder's estimate.
        let duration = if song.duration > 0.0 {
            song.duration
        } else {
            source.total_duration().map(|d| d.as_secs_f64()).unwrap_or(0.0)
        };
        Ok((source.convert_samples(), duration))
    }

    /// Forget any song transition in progress (pre-opened next song, fading sink).
    fn clear_transition(&mut self) {
        self.upcoming = None;
        self.fading = None;
        self.preload_failed = false;
    }

    /// (Re)load the current track into a fresh sink, starting at `start` seconds.
    fn load_current(&mut self, start: f64, autoplay: bool) {
        self.sink = None;
        self.ctl = None;
        self.clear_transition();
        self.error = None;
        // Set even if opening fails below: the old song's spot isn't this one's.
        self.resume_at = start;
        let Some(song) = self.current().cloned() else {
            self.playing = false;
            return;
        };
        let (source, duration) = match Self::open(&song) {
            Ok(x) => x,
            Err(e) => {
                self.error = Some(e);
                self.playing = false;
                return;
            }
        };
        self.duration = duration;
        let volume = self.volume;
        let handle = match self.ensure_stream() {
            Ok(h) => h.clone(),
            Err(e) => {
                self.error = Some(e);
                self.playing = false;
                return;
            }
        };
        let sink = match Sink::try_new(&handle) {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(format!("Audio error: {e}"));
                self.playing = false;
                return;
            }
        };
        sink.set_volume(volume * volume); // perceptual curve
        let ctl = TrackCtl::new();
        sink.append(Track::new(source, ctl.clone(), Duration::ZERO));
        if start > 0.5 {
            let _ = sink.try_seek(Duration::from_secs_f64(start));
        }
        if autoplay {
            sink.play();
        } else {
            sink.pause();
        }
        self.playing = autoplay;
        self.sink = Some(sink);
        self.ctl = Some(ctl);
    }

    /// Put back the queue from last time, paused. Doesn't open the audio
    /// device: pressing play does that, from `resume_at`.
    fn restore(&mut self, r: Restored) {
        if !self.tracks.is_empty() || r.songs.is_empty() {
            return;
        }
        self.tracks = r.songs;
        self.order = r.order;
        self.cursor = r.index.min(self.order.len().saturating_sub(1));
        self.queue_version += 1;

        let mut at = r.position;
        let there = |i: usize| {
            self.order.get(i).and_then(|t| self.tracks.get(*t)).is_some_and(|s| Path::new(&s.path).is_file())
        };
        if !there(self.cursor) {
            // The file was moved or deleted: the next song that can play. If
            // none is found (say, a drive that isn't plugged in), stay here.
            let started = Instant::now();
            let next = (self.cursor + 1..self.order.len())
                .chain(0..self.cursor)
                .take_while(|_| started.elapsed() < RESTORE_SEARCH)
                .find(|i| there(*i));
            if let Some(i) = next {
                self.cursor = i;
                at = 0.0;
            }
        }
        let Some(song) = self.current().cloned() else { return };
        // Imported files have no stored length: ask the file, for the seek bar.
        self.duration = if song.duration > 0.0 {
            song.duration
        } else {
            Self::open(&song).map(|(_, d)| d).unwrap_or(0.0)
        };
        // Stopped right at the end: start it over instead of playing nothing.
        if self.duration > 0.0 && at > self.duration - 1.0 {
            at = 0.0;
        }
        self.resume_at = at;
    }

    /// Make the upcoming song the current one (it has started playing).
    fn promote(&mut self, up: Upcoming) {
        if let Some(order) = up.new_order {
            self.order = order;
            self.queue_version += 1;
        }
        self.cursor = up.cursor.min(self.order.len().saturating_sub(1));
        self.duration = up.duration;
        self.ctl = Some(up.ctl);
        self.resume_at = 0.0;
        self.error = None;
        self.preload_failed = false;
    }

    /// Notice a gapless hand-over that already happened in the audio output,
    /// and drop a crossfaded-out sink once it's silent. Returns true on change.
    fn sync(&mut self) -> bool {
        let mut changed = false;
        if self.upcoming.as_ref().is_some_and(|u| u.held.is_none() && u.ctl.started()) {
            let up = self.upcoming.take().unwrap();
            self.promote(up);
            changed = true;
        }
        if self.fading.as_ref().is_some_and(|f| f.empty()) {
            self.fading = None;
        }
        changed
    }

    /// Throw away the pre-opened next song (the queue or settings changed).
    fn drop_upcoming(&mut self) {
        self.preload_failed = false;
        let Some(up) = self.upcoming.take() else { return };
        if up.held.is_none() && !up.ctl.cancel() {
            // It slipped into playback just now: it's the current song.
            self.promote(up);
        }
    }

    /// Keep the pre-opened next song only if it's still the right one.
    fn revalidate_upcoming(&mut self) {
        let Some(up) = &self.upcoming else {
            self.preload_failed = false;
            return;
        };
        let still = match auto_next(self.order.len(), self.cursor, self.repeat, self.shuffle) {
            Some(AutoNext::Same) => up.new_order.is_none() && up.cursor == self.cursor,
            Some(AutoNext::At(i)) => up.new_order.is_none() && up.cursor == i,
            Some(AutoNext::Reshuffle) => up.new_order.is_some(),
            None => false,
        };
        let same_song = up.new_order.is_some()
            || self.order.get(up.cursor).and_then(|t| self.tracks.get(*t)).map(|s| s.id) == Some(up.song_id);
        if !(still && same_song) {
            self.drop_upcoming();
        }
    }

    /// Near the end of a song, open the next one: queue it on the same sink
    /// (gapless) or keep it ready for a crossfade.
    fn prepare_next(&mut self) {
        if !self.playing || self.upcoming.is_some() || self.preload_failed || self.sink.is_none() {
            return;
        }
        let remaining = self.duration - self.position();
        if self.duration > 0.0 && remaining > PRELOAD_LEAD + self.crossfade {
            return;
        }
        let Some(next) = auto_next(self.order.len(), self.cursor, self.repeat, self.shuffle) else { return };
        let (cursor, new_order) = match next {
            AutoNext::Same => (self.cursor, None),
            AutoNext::At(i) => (i, None),
            AutoNext::Reshuffle => {
                let cur = self.order.get(self.cursor).copied();
                (0, Some(reshuffled(&mut self.rng, self.tracks.len(), cur)))
            }
        };
        let order = new_order.as_ref().unwrap_or(&self.order);
        let Some(song) = order.get(cursor).and_then(|t| self.tracks.get(*t)).cloned() else { return };
        let (source, duration) = match Self::open(&song) {
            Ok(x) => x,
            Err(_) => {
                // Let the normal end-of-song path report the error.
                self.preload_failed = true;
                return;
            }
        };
        let ctl = TrackCtl::new();
        let crossfade = use_crossfade(self.crossfade, next, self.duration, duration);
        let held = if crossfade {
            Some(source)
        } else {
            self.sink.as_ref().unwrap().append(Track::new(source, ctl.clone(), Duration::ZERO));
            None
        };
        self.upcoming = Some(Upcoming { cursor, new_order, song_id: song.id, duration, ctl, held });
    }

    /// Start the crossfade once the current song is close enough to its end.
    fn maybe_start_crossfade(&mut self) -> bool {
        let Some(up) = &self.upcoming else { return false };
        if up.held.is_none() || !self.playing {
            return false;
        }
        let remaining = self.duration - self.position();
        // Never let a fade take more than half of either song.
        let len = self.crossfade.min(up.duration / 2.0).min(self.duration / 2.0);
        if remaining > len {
            return false;
        }
        let fade = Duration::from_secs_f64(remaining.max(0.05));
        let mut up = self.upcoming.take().unwrap();
        let source = up.held.take().unwrap();
        let volume = self.volume;
        let handle = match self.ensure_stream() {
            Ok(h) => h.clone(),
            Err(_) => return false,
        };
        let Ok(sink) = Sink::try_new(&handle) else {
            // No second sink: fall back to a plain gapless hand-over.
            if let Some(s) = &self.sink {
                s.append(Track::new(source, up.ctl.clone(), Duration::ZERO));
            }
            self.upcoming = Some(up);
            return false;
        };
        sink.set_volume(volume * volume);
        sink.append(Track::new(source, up.ctl.clone(), fade));
        sink.play();
        if let Some(c) = &self.ctl {
            c.fade_out(fade);
        }
        self.fading = self.sink.replace(sink);
        self.promote(up);
        true
    }

    fn advance(&mut self, by_user: bool) {
        if self.order.is_empty() {
            return;
        }
        if !by_user && self.repeat == Repeat::One {
            self.load_current(0.0, true);
            return;
        }
        if self.cursor + 1 < self.order.len() {
            self.cursor += 1;
            self.load_current(0.0, true);
            return;
        }
        // Reached the end of the queue: wrap around.
        if self.shuffle {
            let cur = self.order.get(self.cursor).copied();
            self.order = reshuffled(&mut self.rng, self.tracks.len(), cur);
            self.queue_version += 1;
        }
        self.cursor = 0;
        if self.repeat == Repeat::All {
            self.load_current(0.0, true);
        } else if by_user {
            self.load_current(0.0, false);
        } else {
            self.sink = None;
            self.ctl = None;
            self.clear_transition();
            self.playing = false;
            self.resume_at = 0.0;
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        // Catch up with a gapless hand-over first, so the command applies to
        // the song that's actually playing.
        self.sync();
        match cmd {
            Cmd::Load(songs, start) => {
                if songs.is_empty() {
                    return;
                }
                let start = start.min(songs.len() - 1);
                self.tracks = songs;
                self.order = (0..self.tracks.len()).collect();
                self.cursor = start;
                if self.shuffle {
                    self.rebuild_order();
                }
                self.queue_version += 1;
                self.load_current(0.0, true);
            }
            Cmd::Restore(r) => self.restore(r),
            Cmd::PlayNext(song) => {
                self.tracks.push(song);
                let idx = self.tracks.len() - 1;
                if self.order.is_empty() {
                    self.order.push(idx);
                    self.cursor = 0;
                    self.load_current(0.0, true);
                } else {
                    self.order.insert(self.cursor + 1, idx);
                    self.revalidate_upcoming();
                }
                self.queue_version += 1;
            }
            Cmd::Enqueue(songs) => {
                let was_empty = self.order.is_empty();
                for s in songs {
                    self.tracks.push(s);
                    self.order.push(self.tracks.len() - 1);
                }
                self.queue_version += 1;
                if was_empty && !self.order.is_empty() {
                    self.cursor = 0;
                    self.load_current(0.0, true);
                } else {
                    self.revalidate_upcoming();
                }
            }
            Cmd::Toggle => {
                if self.playing {
                    self.handle(Cmd::Pause)
                } else {
                    self.handle(Cmd::Play)
                }
            }
            Cmd::Play => {
                if self.current().is_none() {
                    return;
                }
                match &self.sink {
                    Some(s) if !s.empty() => {
                        s.play();
                        if let Some(f) = &self.fading {
                            f.play();
                        }
                        self.playing = true;
                    }
                    _ => {
                        let at = self.resume_at;
                        self.load_current(at, true);
                    }
                }
            }
            Cmd::Pause => {
                if let Some(s) = &self.sink {
                    s.pause();
                    self.resume_at = s.get_pos().as_secs_f64();
                }
                if let Some(f) = &self.fading {
                    f.pause();
                }
                self.playing = false;
            }
            Cmd::Next => self.advance(true),
            Cmd::Prev => {
                if self.position() > 3.0 || self.cursor == 0 {
                    let play = self.playing;
                    self.load_current(0.0, play || self.sink.is_none());
                } else {
                    self.cursor -= 1;
                    self.load_current(0.0, true);
                }
            }
            Cmd::Jump(i) => {
                if i < self.order.len() {
                    self.cursor = i;
                    self.load_current(0.0, true);
                }
            }
            Cmd::Seek(secs) => {
                let secs = secs.max(0.0);
                // A seek ends any crossfade: the old song stops right away.
                self.fading = None;
                match &self.sink {
                    Some(s) if !s.empty() => {
                        if s.try_seek(Duration::from_secs_f64(secs)).is_err() {
                            let play = self.playing;
                            self.load_current(secs, play);
                        }
                    }
                    _ => self.resume_at = secs,
                }
            }
            Cmd::Volume(v) => {
                self.volume = v.clamp(0.0, 1.0);
                for s in self.sink.iter().chain(self.fading.iter()) {
                    s.set_volume(self.volume * self.volume);
                }
            }
            Cmd::Shuffle(on) => {
                if self.shuffle != on {
                    self.shuffle = on;
                    self.rebuild_order();
                    self.revalidate_upcoming();
                }
            }
            Cmd::Repeat(r) => {
                self.repeat = r;
                self.revalidate_upcoming();
            }
            Cmd::Crossfade(secs) => {
                let secs = if secs.is_finite() { secs.clamp(0.0, MAX_CROSSFADE) as f64 } else { 0.0 };
                if secs != self.crossfade {
                    self.crossfade = secs;
                    // A pre-opened song was set up for the old mode.
                    self.drop_upcoming();
                }
            }
            Cmd::Stop => {
                self.sink = None;
                self.ctl = None;
                self.clear_transition();
                self.playing = false;
                self.resume_at = 0.0;
            }
            Cmd::Forget(id) => {
                let Some(ti) = self.tracks.iter().position(|s| s.id == id) else { return };
                // Track indexes shift below; re-open the next song afterwards.
                self.drop_upcoming();
                let cur_id = self.current().map(|s| s.id);
                // Remove from order, then fix indexes above ti.
                if let Some(oi) = self.order.iter().position(|i| *i == ti) {
                    self.order.remove(oi);
                    if oi < self.cursor {
                        self.cursor -= 1;
                    }
                }
                self.tracks.remove(ti);
                for i in self.order.iter_mut() {
                    if *i > ti {
                        *i -= 1;
                    }
                }
                self.queue_version += 1;
                if cur_id == Some(id) {
                    if self.cursor >= self.order.len() {
                        self.cursor = 0;
                        self.sink = None;
                        self.ctl = None;
                        self.clear_transition();
                        self.playing = false;
                        self.resume_at = 0.0;
                    } else {
                        let play = self.playing;
                        self.load_current(0.0, play);
                    }
                }
            }
        }
        if self.playing {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.idle_since = Some(Instant::now());
        }
    }

    /// Periodic housekeeping. Returns true if the state changed.
    fn tick(&mut self) -> bool {
        if self.playing {
            let mut changed = self.sync();
            if let Some(s) = &self.sink {
                if s.empty() {
                    self.advance(false);
                    return true;
                }
            }
            changed |= self.maybe_start_crossfade();
            self.prepare_next();
            return changed;
        }
        // Not playing: release the audio device after a while (frees the
        // audio thread's mixer + device buffers; resumes transparently).
        if let Some(t) = self.idle_since {
            if t.elapsed() >= IDLE_RELEASE && self.stream.is_some() {
                if let Some(s) = &self.sink {
                    self.resume_at = s.get_pos().as_secs_f64();
                }
                self.sink = None;
                self.ctl = None;
                self.clear_transition();
                self.stream = None;
                return false;
            }
        } else {
            self.idle_since = Some(Instant::now());
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    fn song(id: i64) -> Song {
        Song {
            id,
            yt_id: None,
            title: format!("Song {id}"),
            artist: String::new(),
            duration: 100.0 + id as f64,
            path: format!("/nowhere/{id}.mp3"),
            thumb: None,
            added_at: 0,
        }
    }

    /// An engine with a queue but no audio device (none is opened by these tests).
    fn engine(n: i64, cursor: usize) -> Engine {
        let mut e = Engine::new(1.0, false, Repeat::Off);
        e.tracks = (1..=n).map(song).collect();
        e.order = (0..n as usize).collect();
        e.cursor = cursor;
        e
    }

    /// Pretend the next song was queued gaplessly on the current sink.
    fn queue_gapless(e: &mut Engine, cursor: usize, new_order: Option<Vec<usize>>) -> Arc<TrackCtl> {
        let order = new_order.as_ref().unwrap_or(&e.order);
        let s = &e.tracks[order[cursor]];
        let ctl = TrackCtl::new();
        e.upcoming =
            Some(Upcoming { cursor, new_order, song_id: s.id, duration: s.duration, ctl: ctl.clone(), held: None });
        ctl
    }

    /// What the audio output does when it reaches a queued track.
    fn start_playing(ctl: &Arc<TrackCtl>) {
        let mut t = Track::new(SamplesBuffer::new(1, 100, vec![0.0f32; 4]), ctl.clone(), Duration::ZERO);
        t.next();
    }

    #[test]
    fn auto_next_follows_queue_rules() {
        use AutoNext::*;
        assert_eq!(auto_next(0, 0, Repeat::All, false), None);
        assert_eq!(auto_next(3, 0, Repeat::Off, false), Some(At(1)));
        assert_eq!(auto_next(3, 2, Repeat::Off, false), None);
        assert_eq!(auto_next(3, 2, Repeat::All, false), Some(At(0)));
        assert_eq!(auto_next(3, 2, Repeat::All, true), Some(Reshuffle));
        assert_eq!(auto_next(3, 1, Repeat::One, true), Some(Same));
        assert_eq!(auto_next(1, 0, Repeat::One, false), Some(Same));
    }

    #[test]
    fn repeat_button_cycles_off_all_one() {
        assert_eq!(Repeat::Off.cycle(), Repeat::All);
        assert_eq!(Repeat::All.cycle(), Repeat::One);
        assert_eq!(Repeat::One.cycle(), Repeat::Off);
        for r in [Repeat::Off, Repeat::All, Repeat::One] {
            assert_eq!(Repeat::from_index(r.index()), r);
            assert_eq!(Repeat::parse(r.as_str()), r);
        }
        assert_eq!(Repeat::from_index(7), Repeat::Off);
        assert_eq!(Repeat::parse("nonsense"), Repeat::Off);
    }

    #[test]
    fn repeat_one_never_crossfades_into_itself() {
        assert!(!use_crossfade(5.0, AutoNext::Same, 200.0, 200.0));
        assert!(use_crossfade(5.0, AutoNext::At(1), 200.0, 180.0));
        assert!(use_crossfade(5.0, AutoNext::Reshuffle, 200.0, 180.0));
        assert!(!use_crossfade(0.0, AutoNext::At(1), 200.0, 180.0));
        assert!(!use_crossfade(5.0, AutoNext::At(1), 0.0, 180.0), "unknown length");
    }

    #[test]
    fn repeat_one_loops_the_same_song_gaplessly() {
        let mut e = engine(3, 1);
        e.handle(Cmd::Repeat(Repeat::One));
        // Near the end, the same song is queued again on the same sink.
        let ctl = queue_gapless(&mut e, 1, None);
        e.revalidate_upcoming();
        assert!(e.upcoming.is_some(), "the queued copy of the same song is kept");
        start_playing(&ctl);
        assert!(e.sync());
        assert_eq!(e.cursor, 1);
        assert_eq!(e.current().unwrap().id, 2, "still song 2");
        assert!(Arc::ptr_eq(e.ctl.as_ref().unwrap(), &ctl), "now playing the new copy");
    }

    #[test]
    fn repeat_one_restarts_the_song_when_it_ends_without_a_queued_copy() {
        let mut e = engine(3, 1);
        e.handle(Cmd::Repeat(Repeat::One));
        e.advance(false);
        assert_eq!(e.cursor, 1, "the song ended on its own: same song again");
    }

    #[test]
    fn next_still_skips_while_looping_one_song() {
        let mut e = engine(3, 1);
        e.handle(Cmd::Repeat(Repeat::One));
        let ctl = queue_gapless(&mut e, 1, None);
        e.handle(Cmd::Next);
        assert_eq!(e.cursor, 2, "Next goes to the next song");
        assert!(e.upcoming.is_none());
        assert!(!ctl.started());
        assert_eq!(e.repeat, Repeat::One, "and the loop stays on for that song");
        // At the end of the queue, Next wraps around to the first song.
        e.handle(Cmd::Next);
        assert_eq!(e.cursor, 0);
        e.handle(Cmd::Prev);
        assert_eq!(e.cursor, 0, "Prev at the start restarts the song");
    }

    #[test]
    fn turning_repeat_one_off_drops_the_queued_copy() {
        let mut e = engine(3, 0);
        e.handle(Cmd::Repeat(Repeat::One));
        queue_gapless(&mut e, 0, None);
        e.handle(Cmd::Repeat(Repeat::Off));
        assert!(e.upcoming.is_none(), "song 2 comes next instead of song 1 again");
    }

    #[test]
    fn repeat_state_is_reported_to_the_ui() {
        let mut e = engine(2, 0);
        e.handle(Cmd::Repeat(Repeat::One));
        let st = e.snapshot();
        assert_eq!(st.repeat, Repeat::One);
        assert_eq!(serde_json::to_value(&st).unwrap()["repeat"], "one");
    }

    #[test]
    fn reshuffle_never_repeats_the_last_song_first() {
        let mut rng = Rng::new();
        for _ in 0..200 {
            let o = reshuffled(&mut rng, 4, Some(2));
            assert_ne!(o[0], 2);
            let mut sorted = o.clone();
            sorted.sort();
            assert_eq!(sorted, vec![0, 1, 2, 3]);
        }
        assert_eq!(reshuffled(&mut rng, 1, Some(0)), vec![0]);
    }

    #[test]
    fn gapless_hand_over_moves_to_the_next_song() {
        let mut e = engine(3, 0);
        let ctl = queue_gapless(&mut e, 1, None);
        assert!(!e.sync(), "nothing happens until the output reaches it");
        start_playing(&ctl);
        assert!(e.sync());
        assert_eq!(e.cursor, 1);
        assert_eq!(e.current().unwrap().id, 2);
        assert_eq!(e.duration, 102.0);
        assert!(e.upcoming.is_none());
        assert!(Arc::ptr_eq(e.ctl.as_ref().unwrap(), &ctl));
    }

    #[test]
    fn wrap_around_reshuffle_is_applied_on_hand_over() {
        let mut e = engine(3, 2);
        let v = e.queue_version;
        let ctl = queue_gapless(&mut e, 0, Some(vec![1, 2, 0]));
        start_playing(&ctl);
        e.sync();
        assert_eq!(e.order, vec![1, 2, 0]);
        assert_eq!(e.cursor, 0);
        assert_eq!(e.current().unwrap().id, 2);
        assert!(e.queue_version > v);
    }

    #[test]
    fn changing_repeat_cancels_a_queued_song_that_no_longer_fits() {
        let mut e = engine(3, 0);
        let ctl = queue_gapless(&mut e, 1, None);
        e.handle(Cmd::Repeat(Repeat::One));
        assert!(e.upcoming.is_none());
        assert!(!ctl.started());
        // The queued source was cancelled: it produces no audio.
        let t = Track::new(SamplesBuffer::new(1, 100, vec![1.0f32; 4]), ctl, Duration::ZERO);
        assert_eq!(t.count(), 0);
    }

    #[test]
    fn repeat_all_keeps_a_queued_next_song_mid_queue() {
        let mut e = engine(3, 0);
        let ctl = queue_gapless(&mut e, 1, None);
        e.handle(Cmd::Repeat(Repeat::All));
        assert!(e.upcoming.is_some(), "song 2 is still next");
        assert!(!ctl.started());
        assert!(ctl.cancel(), "and it was not cancelled");
    }

    #[test]
    fn play_next_replaces_the_queued_song() {
        let mut e = engine(3, 0);
        let ctl = queue_gapless(&mut e, 1, None);
        e.handle(Cmd::PlayNext(song(9)));
        assert!(e.upcoming.is_none());
        let t = Track::new(SamplesBuffer::new(1, 100, vec![1.0f32; 4]), ctl, Duration::ZERO);
        assert_eq!(t.count(), 0, "old next song cancelled");
    }

    #[test]
    fn enqueue_at_the_end_keeps_the_queued_song() {
        let mut e = engine(3, 0);
        queue_gapless(&mut e, 1, None);
        e.handle(Cmd::Enqueue(vec![song(9)]));
        assert!(e.upcoming.is_some());
    }

    #[test]
    fn a_hand_over_that_already_happened_wins_over_a_command() {
        let mut e = engine(3, 0);
        let ctl = queue_gapless(&mut e, 1, None);
        start_playing(&ctl);
        // The output moved on before the engine noticed; Repeat One now
        // applies to song 2, the one actually playing.
        e.handle(Cmd::Repeat(Repeat::One));
        assert_eq!(e.current().unwrap().id, 2);
    }

    #[test]
    fn crossfade_setting_is_clamped_and_drops_the_queued_song() {
        let mut e = engine(3, 0);
        queue_gapless(&mut e, 1, None);
        e.handle(Cmd::Crossfade(99.0));
        assert_eq!(e.crossfade, MAX_CROSSFADE as f64);
        assert!(e.upcoming.is_none());
        e.handle(Cmd::Crossfade(f32::NAN));
        assert_eq!(e.crossfade, 0.0);
        e.handle(Cmd::Crossfade(-3.0));
        assert_eq!(e.crossfade, 0.0);
    }

    #[test]
    fn forgetting_a_song_drops_the_queued_one() {
        let mut e = engine(3, 0);
        queue_gapless(&mut e, 1, None);
        e.handle(Cmd::Forget(3));
        assert!(e.upcoming.is_none());
        assert_eq!(e.order.len(), 2);
    }

    /// A 16-bit mono WAV file with `secs` seconds of a constant tone.
    fn write_wav(path: &std::path::Path, rate: u32, secs: u32) {
        let samples = rate * secs;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + samples * 2).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&1u16.to_le_bytes()); // mono
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * 2).to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&(samples * 2).to_le_bytes());
        for _ in 0..samples {
            b.extend_from_slice(&16384i16.to_le_bytes());
        }
        std::fs::write(path, b).unwrap();
    }

    /// Two playable files and one that doesn't exist (song 2).
    fn restorable(dir: &std::path::Path) -> Vec<Song> {
        std::fs::create_dir_all(dir).unwrap();
        (1..=3)
            .map(|id| {
                let mut s = song(id);
                let path = dir.join(format!("{id}.wav"));
                if id != 2 {
                    write_wav(&path, 1000, 30);
                }
                s.path = path.to_string_lossy().into_owned();
                s.duration = 0.0; // like an imported file
                s
            })
            .collect()
    }

    #[test]
    fn restoring_shows_the_last_song_paused_at_its_spot() {
        let dir = std::env::temp_dir().join(format!("rr-restore-{}", std::process::id()));
        let songs = restorable(&dir);
        let restore = |index, position| {
            let mut e = Engine::new(1.0, true, Repeat::Off);
            e.handle(Cmd::Restore(Restored { songs: songs.clone(), order: vec![2, 0, 1], index, position }));
            e
        };

        let mut e = restore(1, 12.5);
        let st = e.snapshot();
        assert_eq!(st.current.as_ref().unwrap().id, 1);
        assert!(!st.playing, "opening the app never starts the music by itself");
        assert_eq!((st.index, st.position), (1, 12.5));
        assert!((st.duration - 30.0).abs() < 0.01, "length read from the file: {}", st.duration);
        assert_eq!(st.queue.iter().map(|s| s.id).collect::<Vec<_>>(), vec![3, 1, 2], "same shuffled order");
        assert!(e.stream.is_none(), "the audio device stays closed until play");
        assert!(st.error.is_none());
        // What gets saved next is what was restored.
        let again = crate::Session::from_state(&st);
        assert_eq!((again.songs, again.order), (vec![1, 2, 3], vec![2, 0, 1]));
        assert_eq!((again.index, again.position), (1, 12.5));
        // Turning shuffle off brings back the original order.
        e.handle(Cmd::Shuffle(false));
        assert_eq!(e.snapshot().queue.iter().map(|s| s.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(e.current().unwrap().id, 1);
        // Moving the seek bar before pressing play works too.
        e.handle(Cmd::Seek(20.0));
        assert_eq!(e.position(), 20.0);

        // The file is gone: the next song that can play, from the start.
        let e = restore(2, 12.5);
        assert_eq!((e.current().unwrap().id, e.position()), (3, 0.0));

        // The song had just finished: from the start, not a second of silence.
        let e = restore(1, 29.9);
        assert_eq!((e.current().unwrap().id, e.position()), (1, 0.0));
        std::fs::remove_dir_all(&dir).ok();

        // No file is there (an unplugged drive): keep the song and the spot.
        let e = restore(1, 12.5);
        assert_eq!((e.current().unwrap().id, e.position()), (1, 12.5));
    }

    #[test]
    fn restoring_never_replaces_what_is_already_there() {
        let mut e = engine(3, 1);
        e.handle(Cmd::Restore(Restored { songs: vec![song(9)], order: vec![0], index: 0, position: 5.0 }));
        assert_eq!(e.current().unwrap().id, 2);
        assert_eq!(e.tracks.len(), 3);
    }

    #[test]
    fn a_song_that_cannot_open_does_not_keep_the_last_spot() {
        let mut e = engine(3, 0);
        e.resume_at = 50.0;
        e.handle(Cmd::Next);
        assert!(e.error.is_some(), "no such file");
        assert_eq!((e.cursor, e.position()), (1, 0.0));
        // Same when the last song in the queue is deleted.
        e.cursor = 2;
        e.resume_at = 50.0;
        e.handle(Cmd::Forget(3));
        assert_eq!((e.cursor, e.position()), (0, 0.0));
    }

    #[test]
    fn a_decoded_file_plays_through_a_fading_track() {
        let dir = std::env::temp_dir().join(format!("rr-player-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tone.wav");
        write_wav(&path, 1000, 2);
        let mut s = song(1);
        s.path = path.to_string_lossy().into_owned();
        s.duration = 0.0; // use the decoder's length
        let (source, duration) = Engine::open(&s).unwrap();
        assert!((duration - 2.0).abs() < 0.01, "duration {duration}");
        let out: Vec<f32> = Track::new(source, TrackCtl::new(), Duration::from_millis(500)).collect();
        assert_eq!(out.len(), 2000);
        assert_eq!(out[0], 0.0, "fades in from silence");
        assert!((out[1999] - 0.5).abs() < 0.01, "full level after the fade");
        std::fs::remove_dir_all(&dir).ok();

        s.path = dir.join("missing.wav").to_string_lossy().into_owned();
        assert!(Engine::open(&s).err().unwrap().starts_with("Can't open"));
    }
}
