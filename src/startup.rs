//! "Start with Windows", through the current user's Run key.

use crate::uploader::hidden_command;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "RustMedal";

/// Start hidden in the tray.
pub const BACKGROUND: &str = "--background";
/// Followed by the folder holding config.json: Windows starts programs elsewhere.
pub const FOLDER: &str = "--dir";

fn command_line(exe: &Path, folder: &Path) -> String {
    let folder = folder.display().to_string();
    // A trailing backslash would escape the closing quote.
    let folder = folder.trim_end_matches(std::path::MAIN_SEPARATOR);
    format!(
        "\"{}\" {BACKGROUND} {FOLDER} \"{folder}\"",
        exe.display()
    )
}

fn registered(name: &str) -> bool {
    hidden_command("reg.exe")
        .args(["query", KEY, "/v", name])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn set(name: &str, command: Option<&str>) -> Result<()> {
    if command.is_none() && !registered(name) {
        return Ok(());
    }
    let mut reg = hidden_command("reg.exe");
    match command {
        Some(command) => reg.args(["add", KEY, "/v", name, "/t", "REG_SZ", "/d", command, "/f"]),
        None => reg.args(["delete", KEY, "/v", name, "/f"]),
    };
    let output = reg.output().context("Failed to run reg.exe")?;
    ensure!(
        output.status.success(),
        "Windows refused the change: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub fn is_enabled() -> bool {
    registered(NAME)
}

/// Registers this program, with the current folder, to start at sign-in.
pub fn set_enabled(on: bool) -> Result<()> {
    if !on {
        return set(NAME, None);
    }
    enable_for(&std::env::current_exe()?, &std::env::current_dir()?)
}

pub fn enable_for(exe: &Path, folder: &Path) -> Result<()> {
    set(NAME, Some(&command_line(exe, folder)))
}

/// Turns startup off only if it is this program that would be started.
pub fn disable_for(exe: &Path) -> Result<()> {
    let output = hidden_command("reg.exe")
        .args(["query", KEY, "/v", NAME])
        .output()
        .context("Failed to run reg.exe")?;
    let entry = String::from_utf8_lossy(&output.stdout).to_lowercase();
    if entry.contains(&exe.display().to_string().to_lowercase()) {
        set(NAME, None)?;
    }
    Ok(())
}

/// The folder named by `--dir`, if any.
pub fn folder_argument(args: &[String]) -> Option<PathBuf> {
    let at = args.iter().position(|a| a == FOLDER)?;
    args.get(at + 1).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_entry_round_trips() {
        let name = format!("RustMedalTest{}", std::process::id());
        let command = command_line(Path::new(r"C:\a b\app.exe"), Path::new(r"D:\my clips\"));
        assert_eq!(
            command,
            r#""C:\a b\app.exe" --background --dir "D:\my clips""#
        );
        set(&name, Some(&command)).unwrap();
        let stored = hidden_command("reg.exe")
            .args(["query", KEY, "/v", &name])
            .output()
            .unwrap();
        let stored = String::from_utf8_lossy(&stored.stdout).into_owned();
        set(&name, None).unwrap();
        assert!(stored.contains(&command), "{stored}");
        assert!(!registered(&name));
        set(&name, None).unwrap(); // removing twice is fine
    }
}
