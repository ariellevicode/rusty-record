//! External helper programs: yt-dlp (downloader) and Deno (JavaScript runtime
//! that yt-dlp needs for YouTube). Fetched once on first use into the app's
//! data folder, so the installer stays tiny. They only run while downloading.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Page that redirects to the newest yt-dlp release (`…/releases/tag/<version>`).
const YTDLP_LATEST_PAGE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest";
/// Small file in the bin folder that remembers the last update check.
const CHECK_FILE: &str = "ytdlp-check.json";
/// Look for a newer yt-dlp at most this often.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// What the automatic yt-dlp check did.
#[derive(Debug, Clone, PartialEq)]
pub enum AutoUpdate {
    /// Checked less than a day ago, nothing done.
    NotDue,
    UpToDate,
    /// Updated to this version.
    Updated(String),
    /// Offline, GitHub unreachable or the update itself failed. Downloads go on
    /// with the yt-dlp we have; we try again in a day.
    Failed(String),
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CheckState {
    /// Unix seconds of the last check.
    last_check: u64,
    /// yt-dlp version installed at the last check ("" = unknown).
    version: String,
}

impl CheckState {
    fn load(bin_dir: &Path) -> CheckState {
        fs::read_to_string(bin_dir.join(CHECK_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    fn save(&self, bin_dir: &Path) {
        if let Ok(json) = serde_json::to_string(self) {
            let _ = fs::write(bin_dir.join(CHECK_FILE), json);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Is a new check due? (Also true if the clock went backwards.)
fn check_due(last_check: u64, now: u64) -> bool {
    now < last_check || now - last_check >= CHECK_EVERY.as_secs()
}

/// Pull the version out of a GitHub release-tag URL, e.g.
/// `https://github.com/yt-dlp/yt-dlp/releases/tag/2025.10.22` → `2025.10.22`.
fn tag_from_location(location: &str) -> Option<String> {
    let tag = location.split("/releases/tag/").nth(1)?;
    let tag = tag.split(['?', '#', '/']).next()?.trim();
    let ok = !tag.is_empty() && tag.len() <= 40 && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    ok.then(|| tag.to_string())
}

/// Newest yt-dlp version on GitHub. One tiny request: we read the redirect
/// target instead of downloading a page or calling the rate-limited API.
fn latest_ytdlp_version() -> Result<String> {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(Duration::from_secs(8)))
        .build()
        .new_agent();
    let resp = agent.get(YTDLP_LATEST_PAGE).call().map_err(|e| anyhow!("{e}"))?;
    let location = header(&resp, "location").ok_or_else(|| anyhow!("GitHub sent no release link"))?;
    tag_from_location(location).ok_or_else(|| anyhow!("unexpected release link: {location}"))
}

#[derive(Debug, Clone)]
pub struct Tools {
    pub ytdlp: PathBuf,
    /// Optional: yt-dlp still works without it but YouTube support degrades.
    pub deno: Option<PathBuf>,
}

#[cfg(windows)]
mod urls {
    pub const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
    pub const YTDLP_NAME: &str = "yt-dlp.exe";
    pub const DENO: &str = "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";
    pub const DENO_NAME: &str = "deno.exe";
}
#[cfg(target_os = "macos")]
mod urls {
    pub const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos";
    pub const YTDLP_NAME: &str = "yt-dlp";
    #[cfg(target_arch = "aarch64")]
    pub const DENO: &str = "https://github.com/denoland/deno/releases/latest/download/deno-aarch64-apple-darwin.zip";
    #[cfg(not(target_arch = "aarch64"))]
    pub const DENO: &str = "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-apple-darwin.zip";
    pub const DENO_NAME: &str = "deno";
}
#[cfg(all(unix, not(target_os = "macos")))]
mod urls {
    #[cfg(target_arch = "aarch64")]
    pub const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux_aarch64";
    #[cfg(not(target_arch = "aarch64"))]
    pub const YTDLP: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux";
    pub const YTDLP_NAME: &str = "yt-dlp";
    #[cfg(target_arch = "aarch64")]
    pub const DENO: &str = "https://github.com/denoland/deno/releases/latest/download/deno-aarch64-unknown-linux-gnu.zip";
    #[cfg(not(target_arch = "aarch64"))]
    pub const DENO: &str = "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-unknown-linux-gnu.zip";
    pub const DENO_NAME: &str = "deno";
}

/// Build a `Command` that never flashes a console window on Windows.
pub fn quiet_command(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

impl Tools {
    pub fn installed(bin_dir: &Path) -> Option<Tools> {
        let ytdlp = bin_dir.join(urls::YTDLP_NAME);
        if !ytdlp.is_file() {
            return None;
        }
        let deno = bin_dir.join(urls::DENO_NAME);
        Some(Tools { ytdlp, deno: deno.is_file().then_some(deno) })
    }

    /// Make sure the tools exist, downloading what's missing.
    /// `progress(message, fraction 0..1)` is called while downloading.
    pub fn ensure(bin_dir: &Path, progress: &dyn Fn(&str, f32)) -> Result<Tools> {
        fs::create_dir_all(bin_dir)?;
        let ytdlp = bin_dir.join(urls::YTDLP_NAME);
        if !ytdlp.is_file() {
            download(urls::YTDLP, &ytdlp, &|f| progress("Getting the downloader (yt-dlp, one time only)…", f))
                .context("downloading yt-dlp")?;
            make_executable(&ytdlp)?;
            // We just fetched the newest one, so no update check for a day.
            CheckState { last_check: now_secs(), version: String::new() }.save(bin_dir);
        }
        let deno = bin_dir.join(urls::DENO_NAME);
        if !deno.is_file() {
            let zip_path = bin_dir.join("deno.zip");
            let res = download(urls::DENO, &zip_path, &|f| {
                progress("Getting the YouTube helper (Deno, one time only)…", f)
            })
            .and_then(|_| extract_one(&zip_path, urls::DENO_NAME, &deno))
            .and_then(|_| make_executable(&deno));
            let _ = fs::remove_file(&zip_path);
            if let Err(e) = res {
                // Not fatal: yt-dlp may still manage without it.
                eprintln!("deno setup failed: {e:#}");
            }
        }
        Ok(Tools { ytdlp, deno: deno.is_file().then_some(deno) })
    }

    /// Self-update yt-dlp (YouTube changes often; this fixes most breakages).
    pub fn update_ytdlp(&self) -> Result<String> {
        let out = quiet_command(&self.ytdlp).arg("-U").output()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            Ok(text.trim().lines().last().unwrap_or("Up to date").to_string())
        } else {
            Err(anyhow!(text.trim().to_string()))
        }
    }

    /// Installed yt-dlp version, e.g. "2025.10.22".
    pub fn ytdlp_version(&self) -> Option<String> {
        let out = quiet_command(&self.ytdlp).arg("--version").output().ok()?;
        let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !v.is_empty()).then_some(v)
    }

    /// Manual update from Settings: update, then remember the version so the
    /// automatic check doesn't redo it today.
    pub fn update_ytdlp_now(&self, bin_dir: &Path) -> Result<String> {
        let msg = self.update_ytdlp()?;
        CheckState { last_check: now_secs(), version: self.ytdlp_version().unwrap_or_default() }.save(bin_dir);
        Ok(msg)
    }

    /// Keep yt-dlp current without the user noticing. At most once a day it
    /// asks GitHub (one small request) for the newest version and, only if
    /// that differs from ours, runs yt-dlp's own updater. Nothing runs in the
    /// background: call it right before a download, while no yt-dlp is
    /// running (replacing a running yt-dlp.exe fails on Windows).
    /// `on_update` is called just before an actual update starts.
    pub fn auto_update_ytdlp(&self, bin_dir: &Path, on_update: &dyn Fn()) -> AutoUpdate {
        let mut state = CheckState::load(bin_dir);
        let now = now_secs();
        if !check_due(state.last_check, now) {
            return AutoUpdate::NotDue;
        }
        // Count failed checks too, so being offline never slows every download.
        state.last_check = now;
        state.save(bin_dir);

        let latest = match latest_ytdlp_version() {
            Ok(v) => v,
            Err(e) => return AutoUpdate::Failed(format!("{e:#}")),
        };
        if state.version != latest {
            state.version = self.ytdlp_version().unwrap_or_default();
        }
        if state.version == latest {
            state.save(bin_dir);
            return AutoUpdate::UpToDate;
        }
        on_update();
        let res = self.update_ytdlp();
        state.version = self.ytdlp_version().unwrap_or_default();
        state.save(bin_dir);
        match res {
            Ok(_) if state.version == latest => AutoUpdate::Updated(latest),
            Ok(msg) => AutoUpdate::Failed(msg),
            Err(e) => AutoUpdate::Failed(format!("{e:#}")),
        }
    }

    pub fn remove(bin_dir: &Path) {
        let _ = fs::remove_file(bin_dir.join(CHECK_FILE));
        let _ = fs::remove_file(bin_dir.join(urls::YTDLP_NAME));
        let _ = fs::remove_file(bin_dir.join(urls::DENO_NAME));
    }
}

/// A response header as text.
pub(crate) fn header<'a, B>(resp: &'a ureq::http::Response<B>, name: &str) -> Option<&'a str> {
    resp.headers().get(name)?.to_str().ok()
}

fn download(url: &str, dest: &Path, progress: &dyn Fn(f32)) -> Result<()> {
    let agent = ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(30))).build().new_agent();
    let resp = agent.get(url).call().map_err(|e| anyhow!("{e}"))?;
    let total: u64 = header(&resp, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut reader = resp.into_body().into_reader();
    let tmp = dest.with_extension("part");
    let mut file = fs::File::create(&tmp)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    let mut last = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        done += n as u64;
        if total > 0 && done - last > 512 * 1024 {
            last = done;
            progress(done as f32 / total as f32);
        }
    }
    file.flush()?;
    drop(file);
    if done == 0 {
        return Err(anyhow!("empty download"));
    }
    fs::rename(&tmp, dest)?;
    progress(1.0);
    Ok(())
}

fn extract_one(zip_path: &Path, name: &str, dest: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(fs::File::open(zip_path)?)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.name()?.rsplit('/').next() == Some(name) {
            let mut out = fs::File::create(dest)?;
            std::io::copy(&mut entry, &mut out)?;
            return Ok(());
        }
    }
    Err(anyhow!("{name} not found in archive"))
}

fn make_executable(_p: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_p, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tag_from_redirect() {
        assert_eq!(
            tag_from_location("https://github.com/yt-dlp/yt-dlp/releases/tag/2025.10.22").as_deref(),
            Some("2025.10.22")
        );
        assert_eq!(tag_from_location("/yt-dlp/yt-dlp/releases/tag/2025.10.22?x=1").as_deref(), Some("2025.10.22"));
        assert_eq!(tag_from_location("https://github.com/yt-dlp/yt-dlp/releases"), None);
        assert_eq!(tag_from_location("https://github.com/x/releases/tag/a b"), None);
        assert_eq!(tag_from_location("https://github.com/x/releases/tag/"), None);
    }

    #[test]
    fn checks_once_a_day() {
        let day = CHECK_EVERY.as_secs();
        assert!(check_due(0, 1_700_000_000));
        assert!(!check_due(1_700_000_000, 1_700_000_000 + day - 1));
        assert!(check_due(1_700_000_000, 1_700_000_000 + day));
        assert!(check_due(1_700_000_000, 1_600_000_000)); // clock went back
    }

    #[test]
    fn check_state_round_trips() {
        let dir = std::env::temp_dir().join(format!("rr-check-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(CheckState::load(&dir).last_check, 0);
        CheckState { last_check: 42, version: "2025.10.22".into() }.save(&dir);
        let s = CheckState::load(&dir);
        assert_eq!((s.last_check, s.version.as_str()), (42, "2025.10.22"));
        let _ = fs::remove_dir_all(&dir);
    }
}
