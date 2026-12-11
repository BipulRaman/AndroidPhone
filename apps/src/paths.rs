//! Well-known locations. Everything Droidport owns lives under one per-user root so the
//! tool needs no admin rights and never touches Android Studio's SDK/AVD/adb state.

use std::path::PathBuf;

pub fn root() -> PathBuf {
    if let Ok(p) = std::env::var("DROIDPORT_HOME") {
        return PathBuf::from(p);
    }
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("Droidport")
}

pub fn sdk_dir() -> PathBuf {
    root().join("sdk")
}
pub fn avd_home() -> PathBuf {
    root().join("avd")
}
pub fn user_home() -> PathBuf {
    root().join("home")
}
pub fn logs_dir() -> PathBuf {
    root().join("logs")
}
pub fn cache_dir() -> PathBuf {
    root().join("cache")
}
pub fn apps_dir() -> PathBuf {
    root().join("apps")
}
/// Copies of the files apps were installed from, for restoring apps Android has lost.
pub fn installers_dir() -> PathBuf {
    root().join("installers")
}
pub fn state_file() -> PathBuf {
    root().join("state.json")
}
pub fn config_file() -> PathBuf {
    root().join("config.json")
}

pub fn ensure_dirs() -> std::io::Result<()> {
    for d in [root(), avd_home(), user_home(), logs_dir(), cache_dir(), apps_dir()] {
        std::fs::create_dir_all(d)?;
    }
    Ok(())
}

/// Directory containing the running executable.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Where Droidport installs itself (per user, no admin rights), like other per-user apps.
/// `DROIDPORT_INSTALL_DIR` overrides it (tests).
pub fn install_dir() -> PathBuf {
    if let Ok(p) = std::env::var("DROIDPORT_INSTALL_DIR") {
        return PathBuf::from(p);
    }
    let base = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    base.join("Programs").join("Droidport")
}

/// The installed windowed program: what shortcuts, file associations and uninstall entries run.
pub fn installed_exe() -> PathBuf {
    install_dir().join("Droidport.exe")
}

/// The command-line twin of the installed program (on the user's PATH as `droidport`).
pub fn cli_exe() -> PathBuf {
    install_dir().join("bin").join("droidport.exe")
}

/// The windowed Droidport that shortcuts point at and that runs the broker: the installed one
/// once Droidport is installed, otherwise this copy (or, for the command-line twin, the
/// windowed program it was made from).
pub fn gui_exe() -> PathBuf {
    let installed = installed_exe();
    if installed.exists() {
        return installed;
    }
    let me = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("Droidport.exe"));
    if crate::win::console_subsystem() {
        if let Some(gui) = me.parent().and_then(|bin| bin.parent()).map(|d| d.join("Droidport.exe")) {
            if gui.exists() {
                return gui;
            }
        }
    }
    me
}

pub const AVD_NAME: &str = "droidport";

/// Per-user pipe so multiple users on one PC (RDS, fast user switching) never collide.
pub fn pipe_name() -> String {
    let user: String = std::env::var("USERNAME")
        .unwrap_or_else(|_| "user".into())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!(r"\\.\pipe\droidport-broker-{user}")
}
