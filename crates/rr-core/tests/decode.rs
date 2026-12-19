//! The player used to crash on every .m4a (rodio 0.20 panics inside
//! `Decoder::new` for MP4 files). These tests open real files the way the
//! player does and check that decoding and seeking work without panicking.

use rodio::Source;
use rr_core::decode::FileSource;
use std::path::PathBuf;
use std::time::Duration;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Decode the whole file and return its length in seconds.
fn play_through(src: FileSource) -> f64 {
    let (ch, rate) = (src.channels() as f64, src.sample_rate() as f64);
    src.count() as f64 / ch / rate
}

#[test]
fn plays_youtube_style_m4a() {
    // Same layout yt-dlp saves for YouTube's audio-only stream (format 140):
    // ftyp, moov, sidx, then moof/mdat fragments.
    let src = FileSource::open(&fixture("youtube-style.m4a")).expect("opens");
    assert_eq!(src.channels(), 2);
    assert_eq!(src.sample_rate(), 44_100);
    let secs = play_through(src);
    assert!((2.8..3.3).contains(&secs), "decoded {secs}s");
}

#[test]
fn plays_plain_m4a_and_mp3() {
    for f in ["plain.m4a", "song.mp3"] {
        let src = FileSource::open(&fixture(f)).unwrap_or_else(|e| panic!("{f}: {e}"));
        let secs = play_through(src);
        assert!((2.8..3.3).contains(&secs), "{f}: decoded {secs}s");
    }
}

#[test]
fn seeks_inside_m4a() {
    for f in ["youtube-style.m4a", "plain.m4a", "song.mp3"] {
        let mut src = FileSource::open(&fixture(f)).unwrap();
        src.try_seek(Duration::from_secs(2)).unwrap_or_else(|e| panic!("{f}: {e}"));
        let left = play_through(src);
        assert!((0.8..1.3).contains(&left), "{f}: {left}s left after seeking to 2s");
        // Seeking past the end is not an error, it just ends the song.
        let mut src = FileSource::open(&fixture(f)).unwrap();
        src.try_seek(Duration::from_secs(60)).unwrap_or_else(|e| panic!("{f}: {e}"));
        assert!(play_through(src) < 0.2);
    }
}

#[test]
fn bad_files_are_errors_not_crashes() {
    let dir = std::env::temp_dir().join(format!("rr-decode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    let missing = dir.join("missing.m4a");
    assert!(FileSource::open(&missing).is_err());

    let junk = dir.join("junk.m4a");
    std::fs::write(&junk, b"this is not audio at all").unwrap();
    assert!(FileSource::open(&junk).is_err());

    // A file cut off halfway (e.g. an interrupted download).
    let whole = std::fs::read(fixture("youtube-style.m4a")).unwrap();
    let cut = dir.join("cut.m4a");
    std::fs::write(&cut, &whole[..whole.len() / 2]).unwrap();
    if let Ok(src) = FileSource::open(&cut) {
        play_through(src);
    }

    // Hebrew and other non-ASCII file names.
    let named = dir.join("שיר אהבה – Café.m4a");
    std::fs::copy(fixture("youtube-style.m4a"), &named).unwrap();
    assert!(play_through(FileSource::open(&named).unwrap()) > 2.8);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn player_loads_m4a_without_crashing() {
    use rr_core::player::Cmd;
    use rr_core::{Player, Repeat, Song};
    let song = Song {
        id: 1,
        yt_id: Some("abc".into()),
        title: "Test".into(),
        artist: String::new(),
        duration: 3.0,
        path: fixture("youtube-style.m4a").to_string_lossy().into(),
        thumb: None,
        added_at: 0,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let player = Player::spawn(0.0, false, Repeat::Off, move |st| {
        let _ = tx.send(st.clone());
    });
    player.send(Cmd::Load(vec![song], 0));
    let st = rx.recv_timeout(Duration::from_secs(10)).expect("audio thread answered");
    assert_eq!(st.current.map(|s| s.id), Some(1));
    // A test machine may have no sound card; that's fine. Failing to read
    // the file is not.
    if let Some(err) = &st.error {
        assert!(err.starts_with("No audio output device"), "{err}");
    }
    player.send(Cmd::Stop);
}
