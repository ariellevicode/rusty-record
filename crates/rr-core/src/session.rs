//! Picking up where you left off: remembers the queue, the current song and
//! the spot in it, so the next start can show them again (paused).
//!
//! The app is often killed rather than closed (Android does it all the time,
//! Windows does it at shutdown), so this can't wait for a clean exit. It
//! saves shortly after anything changes, and every [`SAVE_EVERY`] while a
//! song plays. Nothing is written while the player is paused or idle.
//!
//! Volume, shuffle and repeat live in `settings.json`, not here.

use crate::models::Song;
use crate::player::PlayerState;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// While a song plays, its position is saved this often. Being killed
/// mid-song loses at most this much.
pub const SAVE_EVERY: Duration = Duration::from_secs(10);

/// Wait this long after a change before writing, so a burst (dragging the
/// seek bar, skipping through songs) becomes one write.
const SETTLE: Duration = Duration::from_millis(700);

/// What's stored in `session.json`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Session {
    /// Library ids of the queue's songs, in their original (unshuffled) order.
    pub songs: Vec<i64>,
    /// Play order: indexes into `songs`.
    pub order: Vec<usize>,
    /// Which entry of `order` is the current song.
    pub index: usize,
    /// Seconds into the current song.
    pub position: f64,
}

/// A saved session matched with the library, ready for `Cmd::Restore`.
#[derive(Debug, Clone, PartialEq)]
pub struct Restored {
    pub songs: Vec<Song>,
    /// Play order: indexes into `songs`.
    pub order: Vec<usize>,
    pub index: usize,
    pub position: f64,
}

impl Session {
    pub fn from_state(st: &PlayerState) -> Session {
        // `st.queue` is in play order; `st.order` says where each of its
        // songs sits in the original list, so shuffle can be undone later.
        let mut songs = vec![0; st.queue.len()];
        for (song, track) in st.queue.iter().zip(&st.order) {
            if let Some(slot) = songs.get_mut(*track) {
                *slot = song.id;
            }
        }
        Session {
            songs,
            order: st.order.clone(),
            index: st.index,
            // A tenth of a second is plenty, and keeps the file tidy.
            position: (st.position * 10.0).round() / 10.0,
        }
    }

    /// The saved session, or `None` if there isn't a usable one.
    pub fn load(path: &Path) -> Option<Session> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str::<Session>(&text).ok().filter(|s| !s.songs.is_empty())
    }

    /// Write to a temporary file first, then swap it in, so being killed
    /// halfway never leaves a broken file. An empty queue removes the file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if self.songs.is_empty() {
            return match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(self)?)?;
        std::fs::rename(&tmp, path)
    }

    /// Look the songs up in the library again. Songs deleted since are left
    /// out; if the current one is gone, the next one still there takes its
    /// place, from its start.
    pub fn restore(&self, find: impl Fn(i64) -> Option<Song>) -> Option<Restored> {
        let n = self.songs.len();
        // A damaged or hand-edited file: fall back to the plain order.
        let order = if is_permutation(&self.order, n) { self.order.clone() } else { (0..n).collect() };

        let mut songs = Vec::with_capacity(n);
        let new_place: Vec<Option<usize>> = self
            .songs
            .iter()
            .map(|id| {
                songs.push(find(*id)?);
                Some(songs.len() - 1)
            })
            .collect();
        if songs.is_empty() {
            return None;
        }

        let index = self.index.min(n - 1);
        let before = order[..index].iter().filter(|t| new_place[**t].is_some()).count();
        let kept = new_place[order[index]].is_some();
        let order: Vec<usize> = order.iter().filter_map(|t| new_place[*t]).collect();
        Some(Restored {
            songs,
            index: if before < order.len() { before } else { 0 },
            order,
            position: if kept && self.position.is_finite() { self.position.max(0.0) } else { 0.0 },
        })
    }
}

fn is_permutation(order: &[usize], n: usize) -> bool {
    let mut seen = vec![false; n];
    order.len() == n && order.iter().all(|i| *i < n && !std::mem::replace(&mut seen[*i], true))
}

/// What was last handed over for saving.
struct Mark {
    queue_version: u64,
    index: usize,
    song: Option<i64>,
    playing: bool,
    position: f64,
    at: Instant,
}

/// Decides when a player state is worth saving.
#[derive(Default)]
struct Timing {
    /// `None` until there has been a queue. An empty player at startup must
    /// not wipe the saved session before it's restored.
    last: Option<Mark>,
}

impl Timing {
    fn due(&mut self, st: &PlayerState, now: Instant) -> bool {
        let song = st.current.as_ref().map(|s| s.id);
        let due = match &self.last {
            None => !st.queue.is_empty(),
            Some(m) => {
                let since = now.saturating_duration_since(m.at);
                let expected = if m.playing { m.position + since.as_secs_f64() } else { m.position };
                let jump = if st.playing { 2.0 } else { 0.5 };
                m.queue_version != st.queue_version
                    || m.index != st.index
                    || m.song != song
                    || m.playing != st.playing
                    || (st.position - expected).abs() > jump
                    || (st.playing && since >= SAVE_EVERY)
            }
        };
        if due {
            self.last = Some(Mark {
                queue_version: st.queue_version,
                index: st.index,
                song,
                playing: st.playing,
                position: st.position,
                at: now,
            });
        }
        due
    }
}

struct Disk {
    path: PathBuf,
    /// What the file holds now, so the same thing isn't written twice.
    written: Option<Session>,
    /// Number of the newest session written; older ones are ignored.
    newest: u64,
}

impl Disk {
    fn write(&mut self, number: u64, session: Session) {
        if number <= self.newest {
            return;
        }
        self.newest = number;
        if self.written.as_ref() == Some(&session) {
            return;
        }
        // Antivirus or a backup can hold the file for a moment on Windows.
        for attempt in 1..=3 {
            match session.save(&self.path) {
                Ok(()) => {
                    self.written = Some(session);
                    return;
                }
                Err(_) if attempt < 3 => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => eprintln!("saving the current song and queue failed: {e}"),
            }
        }
    }
}

/// Saves the session as the player changes, on its own thread so the audio
/// thread never waits for the disk. The thread sleeps when there's nothing
/// to save.
pub struct SessionSaver {
    timing: Mutex<(Timing, u64)>,
    tx: Sender<(u64, Session)>,
    disk: Arc<Mutex<Disk>>,
}

impl SessionSaver {
    /// `saved` is what's in the file now.
    pub fn new(path: PathBuf, saved: Option<Session>) -> SessionSaver {
        let disk = Arc::new(Mutex::new(Disk { path, written: saved, newest: 0 }));
        let (tx, rx) = mpsc::channel::<(u64, Session)>();
        let writer = disk.clone();
        let spawned = std::thread::Builder::new().name("rr-session".into()).spawn(move || {
            while let Ok(mut latest) = rx.recv() {
                std::thread::sleep(SETTLE);
                while let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                if let Ok(mut d) = writer.lock() {
                    d.write(latest.0, latest.1);
                }
            }
        });
        if let Err(e) = spawned {
            eprintln!("the current song and queue won't be remembered: {e}");
        }
        SessionSaver { timing: Mutex::new((Timing::default(), 0)), tx, disk }
    }

    /// Call on every player state change. Cheap unless something needs saving.
    pub fn on_change(&self, st: &PlayerState) {
        let Ok(mut t) = self.timing.lock() else { return };
        if t.0.due(st, Instant::now()) {
            t.1 += 1;
            let _ = self.tx.send((t.1, Session::from_state(st)));
        }
    }

    /// Save right now, without waiting: the app is quitting.
    pub fn save_now(&self, st: &PlayerState) {
        let number = {
            let Ok(mut t) = self.timing.lock() else { return };
            if t.0.last.is_none() && st.queue.is_empty() {
                return; // Nothing was ever played or restored.
            }
            t.1 += 1;
            t.1
        };
        if let Ok(mut d) = self.disk.lock() {
            d.write(number, Session::from_state(st));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: i64) -> Song {
        Song {
            id,
            yt_id: None,
            title: format!("Song {id}"),
            artist: String::new(),
            duration: 200.0,
            path: format!("/nowhere/{id}.mp3"),
            thumb: None,
            added_at: 0,
        }
    }

    /// Songs `ids` in their original order, played in `order`.
    fn state(ids: &[i64], order: &[usize], index: usize, position: f64) -> PlayerState {
        let queue: Vec<Song> = order.iter().map(|t| song(ids[*t])).collect();
        PlayerState {
            current: queue.get(index).cloned(),
            queue,
            order: order.to_vec(),
            index,
            position,
            duration: 200.0,
            queue_version: 1,
            ..Default::default()
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rr-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_shuffled_queue_survives_a_restart() {
        let dir = scratch("roundtrip");
        let path = dir.join("session.json");
        // Songs 10, 20, 30, 40 shuffled into 30, 10, 40, 20; 40 is playing.
        let s = Session::from_state(&state(&[10, 20, 30, 40], &[2, 0, 3, 1], 2, 83.4567));
        assert_eq!(s.songs, vec![10, 20, 30, 40], "original order, for when shuffle is turned off");
        s.save(&path).unwrap();
        let r = Session::load(&path).unwrap().restore(|id| Some(song(id))).unwrap();
        assert_eq!(r.order, vec![2, 0, 3, 1]);
        assert_eq!(r.songs[r.order[r.index]].id, 40);
        assert_eq!(r.position, 83.5);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn songs_deleted_since_are_left_out() {
        let s = Session { songs: vec![10, 20, 30, 40], order: vec![2, 0, 3, 1], index: 2, position: 80.0 };
        // An earlier song is gone: still song 40 at the same spot.
        let r = s.restore(|id| (id != 30).then(|| song(id))).unwrap();
        assert_eq!(r.order, vec![0, 2, 1]);
        assert_eq!((r.songs[r.order[r.index]].id, r.position), (40, 80.0));
        // The current song is gone: the one after it, from the start.
        let r = s.restore(|id| (id != 40).then(|| song(id))).unwrap();
        assert_eq!((r.songs[r.order[r.index]].id, r.position), (20, 0.0));
        // The current song and everything after it: back to the top.
        let r = s.restore(|id| (id != 40 && id != 20).then(|| song(id))).unwrap();
        assert_eq!((r.songs[r.order[r.index]].id, r.position), (30, 0.0));
        // Everything is gone.
        assert_eq!(s.restore(|_| None), None);
    }

    #[test]
    fn damaged_files_never_cause_trouble() {
        let dir = scratch("damaged");
        let path = dir.join("session.json");
        assert_eq!(Session::load(&path), None, "first start");
        for bad in ["", "{", "[]", "{}", r#"{"songs":[]}"#, r#"{"songs":"x"}"#] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(Session::load(&path), None, "{bad:?}");
        }
        // Readable, but the numbers make no sense.
        for order in ["[]", "[0,0]", "[0,7]", "[0,1,1]"] {
            std::fs::write(&path, format!(r#"{{"songs":[10,20],"order":{order},"index":9,"position":-5}}"#)).unwrap();
            let r = Session::load(&path).unwrap().restore(|id| Some(song(id))).unwrap();
            assert_eq!((r.order, r.index, r.position), (vec![0, 1], 1, 0.0), "{order}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_queue_forgets_the_session() {
        let dir = scratch("empty");
        let path = dir.join("session.json");
        Session::from_state(&state(&[1], &[0], 0, 5.0)).save(&path).unwrap();
        Session::default().save(&path).unwrap();
        assert!(!path.exists());
        Session::default().save(&path).unwrap(); // already gone: fine
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_on_changes_and_only_now_and_then_while_playing() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut t = Timing::default();
        assert!(!t.due(&PlayerState::default(), t0), "an empty player at startup saves nothing");

        let mut st = state(&[1, 2], &[0, 1], 0, 0.0);
        st.playing = true;
        assert!(t.due(&st, t0), "a song started");
        // Four updates a second for a minute: one save every 10 seconds.
        let mut saves = 0;
        for i in 1..=240 {
            st.position = i as f64 * 0.25;
            saves += t.due(&st, at(st.position)) as u32;
        }
        assert_eq!(saves, 6);

        st.playing = false;
        assert!(t.due(&st, at(60.1)), "paused");
        assert!(!t.due(&st, at(4000.0)), "nothing while it stays paused");
        st.position = 150.0;
        assert!(t.due(&st, at(4001.0)), "seek");
        st.index = 1;
        st.current = Some(song(2));
        assert!(t.due(&st, at(4002.0)), "next song");
        st.volume = 0.1;
        assert!(!t.due(&st, at(4003.0)), "volume is saved with the settings");
        st.queue_version += 1;
        assert!(t.due(&st, at(4004.0)), "queue changed");
        assert!(t.due(&PlayerState::default(), at(4005.0)), "queue emptied");
    }

    #[test]
    fn saves_in_the_background_and_at_exit() {
        let dir = scratch("saver");
        let path = dir.join("session.json");
        let old = Session { songs: vec![7], order: vec![0], index: 0, position: 1.0 };
        old.save(&path).unwrap();
        let saver = SessionSaver::new(path.clone(), Session::load(&path));

        // Quitting before anything was restored keeps the old session.
        saver.on_change(&PlayerState::default());
        saver.save_now(&PlayerState::default());
        assert_eq!(Session::load(&path), Some(old));

        saver.on_change(&state(&[1, 2], &[0, 1], 0, 10.0));
        saver.on_change(&state(&[1, 2], &[0, 1], 1, 20.0));
        let want = Session { songs: vec![1, 2], order: vec![0, 1], index: 1, position: 20.0 };
        for _ in 0..100 {
            if Session::load(&path).as_ref() == Some(&want) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(Session::load(&path), Some(want));

        // At exit the newest state wins over one still waiting to be written.
        saver.on_change(&state(&[1, 2], &[0, 1], 0, 30.0));
        saver.save_now(&state(&[1, 2], &[0, 1], 0, 31.0));
        assert_eq!(Session::load(&path).unwrap().position, 31.0);
        std::thread::sleep(SETTLE + Duration::from_millis(500));
        assert_eq!(Session::load(&path).unwrap().position, 31.0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
