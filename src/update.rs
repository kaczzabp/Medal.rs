//! Updates from GitHub Releases. The release's setup file is the program itself,
//! so updating is downloading it, checking it and swapping the files.

use crate::uploader::hidden_command;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Public repository whose releases the app follows.
pub const REPO: &str = "kaczzabp/Medal.rs";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const ASSET: &str = "RustMedal-Setup.exe";
/// Passed to the new copy so it waits for the old one to close.
pub const UPDATED: &str = "--updated";

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    sha256: String,
}

fn parts(version: &str) -> Option<Vec<u64>> {
    let numbers = version.trim().trim_start_matches('v');
    let mut parts = numbers
        .split('.')
        .map(|n| n.parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    parts.resize(3, 0);
    Some(parts)
}

fn newer(candidate: &str, current: &str) -> bool {
    matches!((parts(candidate), parts(current)), (Some(a), Some(b)) if a > b)
}

/// The release described by GitHub's JSON, if it is newer than `current` and
/// carries a setup file that can be verified.
fn newer_release(json: &Value, current: &str) -> Result<Option<Release>> {
    let tag = json["tag_name"]
        .as_str()
        .context("No version in the release")?;
    if !newer(tag, current) {
        return Ok(None);
    }
    let asset = json["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"] == ASSET)
        .with_context(|| format!("Release {tag} has no {ASSET}"))?;
    let url = asset["browser_download_url"]
        .as_str()
        .context("No download address")?;
    ensure!(
        url.starts_with(&format!("https://github.com/{REPO}/releases/")),
        "Unexpected download address"
    );
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .context("GitHub gave no checksum for the download")?;
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        url: url.to_string(),
        sha256: sha256.to_ascii_lowercase(),
    }))
}

fn curl(args: &[&str]) -> Result<Vec<u8>> {
    let output = hidden_command("curl.exe")
        .args(["-sS", "-f", "-L", "-H", "User-Agent: rust-medal"])
        .args(args)
        .output()
        .context("Failed to run curl.exe")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

pub fn check() -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let body = curl(&[&url]).context("Could not ask GitHub for updates")?;
    newer_release(&serde_json::from_slice(&body)?, VERSION)
}

fn sha256(file: &Path) -> Result<String> {
    let output = hidden_command("certutil.exe")
        .arg("-hashfile")
        .arg(file)
        .arg("SHA256")
        .output()
        .context("Failed to run certutil.exe")?;
    // The hash is the line made only of hex digits (the rest is localised).
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.replace(' ', "").trim().to_ascii_lowercase())
        .find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("Could not checksum the download")
}

fn staged(exe: &Path) -> PathBuf {
    exe.with_extension("new")
}

/// Fetches the release next to `exe`, keeping it only if the checksum matches.
pub fn download(release: &Release, exe: &Path) -> Result<()> {
    let target = staged(exe);
    let result = (|| -> Result<()> {
        let path = target.to_string_lossy();
        curl(&["-o", &path, &release.url]).context("Download failed")?;
        ensure!(
            sha256(&target)? == release.sha256,
            "The download is damaged (checksum mismatch)"
        );
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&target);
    }
    result
}

/// Puts the downloaded program in place of `exe`. Windows lets a running
/// program be renamed, though not overwritten.
pub fn apply(exe: &Path) -> Result<()> {
    let new = staged(exe);
    ensure!(new.exists(), "No downloaded update");
    let old = exe.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).context("Could not move the current program aside")?;
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(e).context("Could not put the update in place");
    }
    Ok(())
}

/// Starts the updated program, which waits for this one to exit.
pub fn restart(exe: &Path) -> Result<()> {
    std::process::Command::new(exe)
        .arg(UPDATED)
        .current_dir(std::env::current_dir()?)
        .spawn()
        .context("Could not start the new version")?;
    Ok(())
}

/// Removes what the last update left behind.
pub fn clean_up(exe: &Path) {
    let _ = std::fs::remove_file(exe.with_extension("old"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str, url: &str, digest: Value) -> Value {
        json!({ "tag_name": tag, "assets": [
            { "name": ASSET, "browser_download_url": url, "digest": digest }
        ]})
    }

    #[test]
    fn only_newer_verifiable_releases_are_offered() {
        assert!(newer("v0.2.0", "0.1.9") && newer("0.10.0", "0.9.0") && newer("1.0", "0.9.9"));
        assert!(!newer("v0.1.0", "0.1.0") && !newer("0.0.9", "0.1.0") && !newer("beta", "0.1.0"));

        let url = format!("https://github.com/{REPO}/releases/download/v0.2.0/{ASSET}");
        let found = newer_release(&release("v0.2.0", &url, json!("sha256:AB")), "0.1.0")
            .unwrap()
            .unwrap();
        assert_eq!((found.version.as_str(), found.sha256.as_str()), ("0.2.0", "ab"));
        let same = release("v0.1.0", &url, json!("sha256:ab"));
        assert_eq!(newer_release(&same, "0.1.0").unwrap(), None);
        // No checksum, or a download from somewhere else, is refused.
        assert!(newer_release(&release("v0.2.0", &url, Value::Null), "0.1.0").is_err());
        let elsewhere = release("v0.2.0", "https://example.com/x.exe", json!("sha256:ab"));
        assert!(newer_release(&elsewhere, "0.1.0").is_err());
    }

    #[test]
    fn swaps_in_a_verified_file() {
        let dir = std::env::temp_dir().join(format!("rm_update_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("rust_medal.exe");
        std::fs::write(&exe, b"old").unwrap();
        assert!(apply(&exe).is_err(), "nothing downloaded yet");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");

        std::fs::write(staged(&exe), b"abc").unwrap();
        assert_eq!(
            sha256(&staged(&exe)).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        apply(&exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"abc");
        clean_up(&exe);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
