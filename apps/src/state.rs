//! Persistent registry of Android apps Droidport has integrated into Windows, plus settings.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::apk::Orientation;
use crate::paths;
use crate::plan::{Backend, Runtime, Store};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppEntry {
    pub package: String,
    pub label: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default)]
    pub orientation: Orientation,
    #[serde(default)]
    pub icon: Option<PathBuf>,
    #[serde(default)]
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Hibernate the VM after this many minutes without any Android window (0 = never).
    pub idle_hibernate_minutes: u32,
    /// Throttle the VM (EcoQoS) while it is idle: no Android window focused, no sound playing
    /// and nothing drawing.
    pub eco_when_unfocused: bool,
    /// Android density = Windows DPI scale * this (1.0 = same physical size as Windows UI).
    pub ui_scale: f32,
    /// Android may use this PC's webcam (as its cameras) and microphone, when an app asks.
    pub pc_camera_mic: bool,
    /// Text copied on Windows can be pasted in Android, and the other way round.
    pub share_clipboard: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { idle_hibernate_minutes: 10, eco_when_unfocused: true, ui_scale: 1.0, pc_camera_mic: true, share_clipboard: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct State {
    #[serde(default)]
    pub apps: BTreeMap<String, AppEntry>,
    /// Apps seen inside Android but not added to the Start Menu (window title/icon cache).
    #[serde(default)]
    pub learned: BTreeMap<String, AppEntry>,
    #[serde(default)]
    pub runtime: Option<Runtime>,
    #[serde(default)]
    pub profile: Option<crate::plan::VmProfile>,
    /// The storage size changed: the next start resets Android's data (it can't be resized in
    /// place) and reinstalls the apps installed from files.
    #[serde(default)]
    pub wipe_pending: bool,
    #[serde(default)]
    pub store: Store,
    #[serde(default)]
    pub backend: Option<Backend>,
    #[serde(default)]
    pub settings: Settings,
}

impl State {
    pub fn load() -> State {
        let mut s: State = std::fs::read(paths::state_file())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if let Some(p) = &mut s.profile {
            p.cores = p.cores.min(crate::plan::MAX_CORES);
        }
        s
    }

    /// Atomic save (write + rename) so a crash never leaves a truncated registry.
    pub fn save(&self) -> Result<()> {
        paths::ensure_dirs()?;
        let path = paths::state_file();
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

/// Taskbar identity for an Android app; shared by its Start Menu shortcut and its window.
pub fn aumid(package: &str) -> String {
    let clean: String = package.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '_' }).collect();
    let mut id = format!("Droidport.{clean}");
    id.truncate(128);
    id
}

#[cfg(test)]
mod tests {
    #[test]
    fn aumid_is_sanitized_and_bounded() {
        assert_eq!(super::aumid("com.example.app"), "Droidport.com.example.app");
        assert_eq!(super::aumid("a b$c"), "Droidport.a_b_c");
        assert!(super::aumid(&"x".repeat(300)).len() <= 128);
    }

    #[test]
    fn state_from_an_older_version_keeps_apps_and_settings() {
        // Written before `pc_camera_mic` existed: one missing field must not reset the registry.
        let old = r#"{"apps":{"a.b":{"package":"a.b","label":"A"}},
                      "settings":{"idle_hibernate_minutes":5,"eco_when_unfocused":false,"ui_scale":1.25}}"#;
        let s: super::State = serde_json::from_str(old).unwrap();
        assert!(s.apps.contains_key("a.b"));
        assert_eq!(s.settings.idle_hibernate_minutes, 5);
        assert!(!s.settings.eco_when_unfocused);
        assert!(s.settings.pc_camera_mic);
    }
}
