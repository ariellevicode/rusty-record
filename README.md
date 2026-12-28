# Rusty Record

A tiny, offline-first music player for Windows. Paste a YouTube link (a song or a whole playlist) to download it, then listen offline. It's built so that **when it's minimized, only the music keeps running**.

## Features

- **Offline playback** of everything you've downloaded or imported (m4a, mp3, flac, wav, ogg).
- **Download from YouTube**: one song, or a whole playlist (unlisted playlists work too). Downloading a YouTube playlist automatically creates a matching playlist here. Downloading the same playlist again later adds only the new songs. YouTube Mix links (`list=RD…`) work too: a Mix has no end, so the first 50 songs are downloaded into a "Mix - <song>" playlist.
- **Playlists**: create, rename, delete, drag to reorder, and drag songs onto a playlist in the sidebar.
- **Playback**: shuffle, repeat (the repeat button goes off → repeat all → loop the current song, shown with a "1"; also on the mini player, the Android notification and the Windows media overlay), a play queue with "play next" and "add to queue", seek, volume and mute.
- **Picks up where you left off**: opening the app shows the last song at the same spot, with the same queue, paused until you press play. This also works when the app was killed or the PC shut down mid-song (the spot is saved every 10 seconds while playing).
- **Mini player** you can turn on and off that stays on top of other windows (button in the bottom right, or from the tray).
- **Media keys** (play/pause, next, previous) work even while the window is closed.
- **Windows media overlay**: the current song, artist and cover show in the volume flyout, quick settings and lock screen, with working play/pause, next and previous buttons, even while the window is closed.
- **System tray** with play/pause, next, previous, open, mini player and quit.
- **Customization**: dark/light theme, accent colour, download folder, and tray behaviour.
- **Songs live next to the app**: downloads go to a `Songs` folder inside the install folder (`%LOCALAPPDATA%\Rusty Record\Songs` for the normal installer). Uninstalling or updating leaves that folder alone. If the install folder isn't writable (e.g. the MSI under Program Files), downloads go to `Music\Rusty Record` instead. You can pick any other folder in Settings.
- **Import** a folder of music you already have.
- Search, multi-select (Ctrl/Shift-click, Ctrl+A), and keyboard shortcuts (Space, R for repeat, Ctrl+F, Enter, Delete, Ctrl+←/→).

## Why it's light on RAM

| | |
|---|---|
| Audio engine | Pure Rust thread (`rodio` + `symphonia`). It doesn't depend on the UI at all. |
| Minimize / close | The window, including its webview, is **destroyed**, not hidden. Only the Rust process and the tray icon remain. Opening the app again rebuilds the window in about a second. |
| Idle | The audio thread sleeps between events, and the audio device is released after 60 s of not playing. |
| Downloads | yt-dlp runs only while a download is in progress. |
| Updates | One sleeping thread checks GitHub 90 s after start and then once a day (a few KB, no window needed). Turn it off in *Settings → Updates*. |
| UI | Plain TypeScript with no framework, about 12 KB gzipped. |
| Installer | Tauri (uses the WebView2 built into Windows), a few MB. |

To check it yourself, open Task Manager, play a song, minimize Rusty Record, and look at its memory use. If you want the window kept in the taskbar instead, turn off *Settings → Minimize to tray*.

## Install

Download `Rusty Record_x.y.z_x64-setup.exe` from the **Releases** page (or from the **Actions** tab → latest run → *Artifacts*) and run it. It installs for your user only, so no admin rights are needed.

The first time you download something, the app fetches **yt-dlp** (the downloader) and **Deno** (a JavaScript runtime that yt-dlp needs for YouTube). That's about 50 MB, one time, saved into the app's data folder. YouTube changes things often and yt-dlp releases fixes quickly, so before a download the app checks at most once a day for a newer yt-dlp and updates it (one small request to GitHub; nothing runs in the background). You can turn this off in **Settings → Downloads**, and **Settings → Downloader → Update** still updates by hand.

> ⚠️ Downloading from YouTube is against YouTube's Terms of Service. Only download things for your own personal listening, and respect the artists. YouTube Music Premium is the official way to listen offline.

## Build it yourself

Requirements: [Rust](https://rustup.rs), [Node.js 20+](https://nodejs.org), and on Windows the "Desktop development with C++" workload from the Visual Studio Build Tools ([Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)).

```powershell
npm install
npm run tauri dev      # run with hot reload
npm run tauri build    # builds the installer into target/release/bundle/
cargo test -p rr-core  # core tests
```

## Project layout

```
crates/rr-core/      platform-independent core (reusable for a future mobile app)
  db.rs              SQLite library: songs, playlists
  player.rs          audio engine thread: queue, shuffle, repeat, seek
  downloader.rs      yt-dlp wrapper: progress parsing, playlist downloads
  links.rs           cleans pasted YouTube links, spots Mixes
  tools.rs           first-run download of yt-dlp + Deno, daily yt-dlp update check
  settings.rs        settings.json
  session.rs         session.json: the queue, song and spot to pick up from
src-tauri/           desktop shell: commands, tray, windows, media keys
src/                 UI (vanilla TypeScript): main window + mini player
.github/workflows/   CI that builds the Windows installer
```

### Mobile later

All the logic lives in `rr-core`, which has no Tauri or desktop dependencies. Tauri 2 can build Android/iOS apps from the same project. Desktop-only parts (tray, media keys, single instance) are already behind `#[cfg(desktop)]`. The main thing a mobile version needs is a different way to download, because yt-dlp can't run as a separate program on phones.

## Releasing

Bump the version in `package.json`, `src-tauri/tauri.conf.json` and `Cargo.toml` (Android takes its version name and code from `tauri.conf.json`), then:

```bash
git tag v0.2.0 && git push --tags
```

CI builds the installer, signs it for the auto-updater, and attaches it to a GitHub Release together with `latest.json`. Installed copies of the app read that file from the newest release and offer the update. The tag has to match the version in `src-tauri/tauri.conf.json`.

### Auto-update signing key (one time)

The updater only installs files signed with your key, so nobody else can push an update to your users.

1. On your own computer, in the project folder, run:
   ```bash
   npx tauri signer generate -w ~/.tauri/rusty-record.key
   ```
   Pick a password when it asks. This writes the private key (`rusty-record.key`) and the public key (`rusty-record.key.pub`). Back up the private key and its password somewhere safe: if you lose them, installed copies can't update any more. Never commit the private key.
2. In GitHub, open the repo's **Settings → Secrets and variables → Actions → New repository secret** and add:
   - `TAURI_SIGNING_PRIVATE_KEY`: the whole contents of `rusty-record.key`
   - `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`: the password you picked
3. Put the contents of `rusty-record.key.pub` in `src-tauri/tauri.conf.json` as `plugins.updater.pubkey`. The public key is safe to commit.

Until the secret is there, builds and releases still work, but they are unsigned and come without `latest.json`, so the app won't see them as updates. Once the secret is added, a release also needs the real public key in `tauri.conf.json`, or CI stops with a message saying so.

## License

MIT
