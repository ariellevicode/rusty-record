//! Runs the real yt-dlp through the app's own download code, against a song
//! served from this machine (no YouTube, no network).
//!
//! The song's name has a curly apostrophe and Hebrew in it, and so does the
//! folder it's saved to. yt-dlp.exe used to print such names in the Windows
//! code page, which stopped us reading its output; its next write then failed
//! with "[Errno 22] Invalid argument" and every download broke.
//!
//! Ignored by default because it needs yt-dlp: the Windows build runs it with
//! `RR_YTDLP` set to a freshly downloaded yt-dlp.exe.

use rr_core::downloader::{run, CancelHandle, DlEvent, Request};
use rr_core::tools::Tools;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;

const NAME: &str = "Rock’n’roll שיר";

#[test]
#[ignore = "needs yt-dlp: set RR_YTDLP"]
fn real_ytdlp_downloads_a_song_with_a_non_ascii_name() {
    let ytdlp = PathBuf::from(std::env::var_os("RR_YTDLP").expect("set RR_YTDLP to yt-dlp's path"));
    assert!(ytdlp.is_file(), "no yt-dlp at {}", ytdlp.display());

    // Any bytes will do: nothing converts the file, yt-dlp only saves it.
    let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut req = Vec::new();
                let mut buf = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = conn.write_all(head.as_bytes());
                if !req.starts_with(b"HEAD") {
                    let _ = conn.write_all(&body);
                }
            });
        }
    });

    let url = format!("http://127.0.0.1:{port}/{}.m4a", percent_encode(NAME));
    let out_dir = std::env::temp_dir().join(format!("rr-real-ytdlp-{}", std::process::id())).join("שירים");
    let _ = std::fs::remove_dir_all(&out_dir);

    let events = std::cell::RefCell::new(Vec::new());
    let mut items = Vec::new();
    run(
        Request { job: 1, url: &url, playlist: false, out_dir: &out_dir, have: None },
        &Tools { ytdlp, deno: None },
        &CancelHandle::default(),
        &|ev| {
            eprintln!("{ev:?}");
            events.borrow_mut().push(ev);
        },
        &mut |meta| items.push(meta),
    );

    let events = events.into_inner();
    let Some(DlEvent::Done { ok, error, cancelled, .. }) = events.last() else { panic!("no Done: {events:?}") };
    assert_eq!(error, &None, "download failed: {events:#?}");
    assert!(!cancelled);
    assert_eq!(*ok, 1, "{events:#?}");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, NAME);
    let saved = PathBuf::from(&items[0].filepath);
    assert!(saved.is_file(), "not saved: {}", saved.display());
    assert_eq!(std::fs::metadata(&saved).unwrap().len(), 200_000);
    let _ = std::fs::remove_dir_all(out_dir.parent().unwrap());
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}
