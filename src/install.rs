//! The installer and uninstaller. The setup file is the app itself: run under a
//! name containing "setup" it installs a copy for the current user, no
//! administrator rights needed.

use crate::startup;
use crate::uploader::hidden_command;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{HSTRING, Interface};

const NAME: &str = "Rust Medal";
const EXE: &str = "rust_medal.exe";
const UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\RustMedal";
pub const UNINSTALL: &str = "--uninstall";

/// Where everything goes.
#[derive(Debug, Clone)]
pub struct Layout {
    pub program: PathBuf,
    /// config.json and the log live here; uninstalling leaves it alone.
    pub data: PathBuf,
    pub clips: PathBuf,
    start_menu: PathBuf,
    desktop: PathBuf,
    uninstall_key: String,
}

impl Layout {
    pub fn for_user() -> Result<Self> {
        let var = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .with_context(|| format!("{name} is not set"))
        };
        let (local, roaming, home) = (var("LOCALAPPDATA")?, var("APPDATA")?, var("USERPROFILE")?);
        Ok(Self {
            program: local.join("Programs").join("RustMedal"),
            data: roaming.join("RustMedal"),
            clips: home.join("Videos").join("RustMedal"),
            start_menu: roaming.join(r"Microsoft\Windows\Start Menu\Programs"),
            desktop: home.join("Desktop"),
            uninstall_key: UNINSTALL_KEY.to_string(),
        })
    }

    pub fn exe(&self) -> PathBuf {
        self.program.join(EXE)
    }

    fn shortcuts(&self) -> [PathBuf; 2] {
        let name = format!("{NAME}.lnk");
        [self.start_menu.join(&name), self.desktop.join(name)]
    }

    /// True if `exe` is the installed copy.
    pub fn is_installed_exe(&self, exe: &Path) -> bool {
        exe.to_string_lossy()
            .eq_ignore_ascii_case(&self.exe().to_string_lossy())
    }
}

/// Whether this file was started as the installer.
pub fn is_setup(exe: &Path) -> bool {
    exe.file_stem()
        .is_some_and(|s| s.to_string_lossy().to_ascii_lowercase().contains("setup"))
}

pub fn install(layout: &Layout, source: &Path, desktop_shortcut: bool) -> Result<()> {
    std::fs::create_dir_all(&layout.program)?;
    std::fs::create_dir_all(&layout.data)?;
    std::fs::copy(source, layout.exe())
        .context("Could not copy the program. If Rust Medal is running, quit it from the tray")?;

    // Keep existing settings; a fresh install saves clips under Videos.
    let config = layout.data.join("config.json");
    if !config.exists() {
        let defaults = crate::config::AppConfig {
            output_dir: layout.clips.clone(),
            first_run: true,
            ..Default::default()
        };
        std::fs::write(&config, serde_json::to_string_pretty(&defaults)?)?;
    }

    let [menu, desktop] = layout.shortcuts();
    create_shortcut(&menu, &layout.exe(), &layout.data)?;
    if desktop_shortcut {
        create_shortcut(&desktop, &layout.exe(), &layout.data)?;
    }

    let exe = layout.exe().display().to_string();
    let values = [
        ("DisplayName", NAME.to_string()),
        ("DisplayVersion", env!("CARGO_PKG_VERSION").to_string()),
        ("DisplayIcon", exe.clone()),
        ("InstallLocation", layout.program.display().to_string()),
        ("UninstallString", format!("\"{exe}\" {UNINSTALL}")),
    ];
    for (name, value) in values {
        let status = hidden_command("reg.exe")
            .args(["add", &layout.uninstall_key, "/v", name, "/d", &value, "/f"])
            .output()?
            .status;
        ensure!(status.success(), "Could not register the app with Windows");
    }
    Ok(())
}

/// Removes the program and its shortcuts. Settings and clips stay.
/// `exe_in_use` is set when the installed copy is the one doing this.
pub fn uninstall(layout: &Layout, exe_in_use: bool) -> Result<()> {
    for shortcut in layout.shortcuts() {
        let _ = std::fs::remove_file(shortcut);
    }
    let _ = hidden_command("reg.exe")
        .args(["delete", &layout.uninstall_key, "/f"])
        .output();
    if exe_in_use {
        delete_after_exit(layout)?;
    } else {
        let _ = std::fs::remove_file(layout.exe());
        let _ = std::fs::remove_dir(&layout.program);
    }
    Ok(())
}

/// A running program cannot delete itself, so a hidden shell does it shortly
/// after. Only our file, then the folder if that left it empty.
fn delete_after_exit(layout: &Layout) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let script = format!(
        "/c ping -n 4 127.0.0.1 >nul & del /q \"{}\" & rmdir \"{}\"",
        layout.exe().display(),
        layout.program.display()
    );
    hidden_command("cmd.exe")
        .raw_arg(script)
        .current_dir(std::env::temp_dir())
        .spawn()?;
    Ok(())
}

fn create_shortcut(link: &Path, target: &Path, working_dir: &Path) -> Result<()> {
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)?;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let shortcut: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shortcut.SetPath(&HSTRING::from(target.as_os_str()))?;
        shortcut.SetWorkingDirectory(&HSTRING::from(working_dir.as_os_str()))?;
        shortcut
            .cast::<IPersistFile>()?
            .Save(&HSTRING::from(link.as_os_str()), true)
            .context("Could not create a shortcut")?;
    }
    Ok(())
}

/// Turns "Start with Windows" on for the installed copy.
pub fn enable_startup(layout: &Layout) -> Result<()> {
    startup::enable_for(&layout.exe(), &layout.data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_and_uninstalls_leaving_settings_and_clips() {
        let root = std::env::temp_dir().join(format!("rm_install_{}", std::process::id()));
        let layout = Layout {
            program: root.join("program"),
            data: root.join("data"),
            clips: root.join("clips"),
            start_menu: root.join("menu"),
            desktop: root.join("desktop"),
            uninstall_key: format!(r"HKCU\Software\RustMedalTest{}", std::process::id()),
        };
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("RustMedal-Setup.exe");
        std::fs::write(&source, b"program").unwrap();
        assert!(is_setup(&source) && !is_setup(&layout.exe()));

        install(&layout, &source, true).unwrap();
        assert!(layout.exe().exists());
        assert!(layout.shortcuts().iter().all(|s| s.exists()));
        let config = std::fs::read_to_string(layout.data.join("config.json")).unwrap();
        assert!(config.contains("clips"));

        // Installing again keeps the user's settings.
        std::fs::write(layout.data.join("config.json"), "mine").unwrap();
        install(&layout, &source, false).unwrap();

        uninstall(&layout, false).unwrap();
        assert!(!layout.program.exists());
        assert!(layout.shortcuts().iter().all(|s| !s.exists()));
        assert_eq!(
            std::fs::read_to_string(layout.data.join("config.json")).unwrap(),
            "mine"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
