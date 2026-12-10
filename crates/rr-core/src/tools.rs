//! External helper programs: yt-dlp (downloader) and Deno (JavaScript runtime
//! that yt-dlp needs for YouTube). Fetched once on first use into the app's
//! data folder, so the installer stays tiny. They only run while downloading.

use anyhow::{anyhow, Context, Result};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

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

    pub fn remove(bin_dir: &Path) {
        let _ = fs::remove_file(bin_dir.join(urls::YTDLP_NAME));
        let _ = fs::remove_file(bin_dir.join(urls::DENO_NAME));
    }
}

fn download(url: &str, dest: &Path, progress: &dyn Fn(f32)) -> Result<()> {
    let resp = ureq::get(url).call().map_err(|e| anyhow!("{e}"))?;
    let total: u64 = resp.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut reader = resp.into_reader();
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
        if entry.name().rsplit('/').next() == Some(name) {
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
