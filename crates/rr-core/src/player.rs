//! Audio engine. Runs on its own thread, completely independent of any UI.
//!
//! The UI (if there is one) sends [`Cmd`]s and receives [`PlayerState`]
//! snapshots through a callback. When nothing is playing for a while the
//! audio device is released so the app idles at ~0% CPU.

use crate::decode::FileSource;
use crate::models::Song;
use crate::util::Rng;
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
    /// Index of `current` inside `queue`.
    pub index: usize,
    pub error: Option<String>,
    /// Bumped whenever the queue itself changes, so UIs can skip re-rendering it.
    pub queue_version: u64,
}

pub enum Cmd {
    /// Replace the queue and start playing at `start`.
    Load(Vec<Song>, usize),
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
            eng.playing = false;
            eng.error = Some("Something went wrong playing this song.".into());
            None
        }
    }
}

/// Release the audio device after this long without playback.
const IDLE_RELEASE: Duration = Duration::from_secs(60);

struct Engine {
    stream: Option<(OutputStream, OutputStreamHandle)>,
    sink: Option<Sink>,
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

    /// (Re)load the current track into a fresh sink, starting at `start` seconds.
    fn load_current(&mut self, start: f64, autoplay: bool) {
        self.sink = None;
        self.error = None;
        let Some(song) = self.current().cloned() else {
            self.playing = false;
            return;
        };
        let source = match FileSource::open(Path::new(&song.path)) {
            Ok(d) => d,
            Err(e) => {
                self.error = Some(format!("Can't play \"{}\": {e}", song.title));
                self.playing = false;
                return;
            }
        };
        // Prefer the length yt-dlp reported (exact); fall back to the decoder's estimate.
        self.duration = if song.duration > 0.0 {
            song.duration
        } else {
            source.total_duration().map(|d| d.as_secs_f64()).unwrap_or(0.0)
        };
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
        sink.append(source);
        if start > 0.5 {
            let _ = sink.try_seek(Duration::from_secs_f64(start));
        }
        if autoplay {
            sink.play();
        } else {
            sink.pause();
        }
        self.playing = autoplay;
        self.resume_at = start;
        self.sink = Some(sink);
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
            self.order = (0..self.tracks.len()).collect();
            self.rng.shuffle(&mut self.order);
            self.queue_version += 1;
        }
        self.cursor = 0;
        if self.repeat == Repeat::All {
            self.load_current(0.0, true);
        } else if by_user {
            self.load_current(0.0, false);
        } else {
            self.sink = None;
            self.playing = false;
            self.resume_at = 0.0;
        }
    }

    fn handle(&mut self, cmd: Cmd) {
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
            Cmd::PlayNext(song) => {
                self.tracks.push(song);
                let idx = self.tracks.len() - 1;
                if self.order.is_empty() {
                    self.order.push(idx);
                    self.cursor = 0;
                    self.load_current(0.0, true);
                } else {
                    self.order.insert(self.cursor + 1, idx);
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
                if let Some(s) = &self.sink {
                    s.set_volume(self.volume * self.volume);
                }
            }
            Cmd::Shuffle(on) => {
                if self.shuffle != on {
                    self.shuffle = on;
                    self.rebuild_order();
                }
            }
            Cmd::Repeat(r) => self.repeat = r,
            Cmd::Stop => {
                self.sink = None;
                self.playing = false;
                self.resume_at = 0.0;
            }
            Cmd::Forget(id) => {
                let cur_id = self.current().map(|s| s.id);
                let Some(ti) = self.tracks.iter().position(|s| s.id == id) else { return };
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
                        self.playing = false;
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
            if let Some(s) = &self.sink {
                if s.empty() {
                    self.advance(false);
                    return true;
                }
            }
            return false;
        }
        // Not playing: release the audio device after a while (frees the
        // audio thread's mixer + device buffers; resumes transparently).
        if let Some(t) = self.idle_since {
            if t.elapsed() >= IDLE_RELEASE && self.stream.is_some() {
                if let Some(s) = &self.sink {
                    self.resume_at = s.get_pos().as_secs_f64();
                }
                self.sink = None;
                self.stream = None;
                return false;
            }
        } else {
            self.idle_since = Some(Instant::now());
        }
        false
    }
}
