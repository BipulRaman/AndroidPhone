//! Emulator display slots (the emulator exposes three user-configurable secondary displays).
//! Each live app window owns one slot; the slot's Android display is resized in place to the
//! window's client area.

use std::time::Duration;

use anyhow::{Result, bail};

use crate::adb::Adb;
use crate::emu::grpc::Ctl;
use crate::pb::ctl::{DisplayConfiguration, DisplayConfigurations};

pub const SLOTS: usize = 3;
/// Emulator multi-display unique ids are "virtual:com.android.emulator.multidisplay:<base+slot>".
const UNIQUE_BASE: u32 = 1_234_561;
/// PUBLIC | OWN_CONTENT_ONLY | SUPPORTS_TOUCH (binds the slot's virtio touchscreen) | TRUSTED.
/// TRUSTED matters: Android 13+ refuses to show activities marked
/// `canDisplayOnRemoteDevices=false` (runtime-permission prompts, among others) on untrusted
/// virtual displays and bounces the whole task to the default display, which blanks the window.
const FLAGS: u32 = 1 | 8 | 64 | 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotCfg {
    pub w: u32,
    pub h: u32,
    pub dpi: u32,
}

/// Android display constraints: 120..=640 dpi, each side >= 320dp, aspect within 21:9.
pub fn clamp(w: u32, h: u32, dpi: u32) -> SlotCfg {
    let mut dpi = dpi.clamp(120, 640);
    let (mut w, mut h) = (w.max(1), h.max(1));
    let scale = (super::frames::MAX_DIM as f32 / w.max(h) as f32).min(1.0);
    if scale < 1.0 {
        w = (w as f32 * scale) as u32;
        h = (h as f32 * scale) as u32;
        dpi = ((dpi as f32 * scale) as u32).max(120);
    }
    let min = 320 * dpi / 160;
    w = w.max(min);
    h = h.max(min);
    if w * 9 > h * 21 {
        w = h * 21 / 9;
    }
    if h * 9 > w * 21 {
        h = w * 21 / 9;
    }
    // Even sizes keep the emulator's scaler and video paths happy.
    SlotCfg { w: w & !1, h: h & !1, dpi }
}

pub fn request(cfgs: &[Option<SlotCfg>; SLOTS]) -> DisplayConfigurations {
    DisplayConfigurations {
        displays: cfgs
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                c.map(|c| DisplayConfiguration { width: c.w, height: c.h, dpi: c.dpi, flags: FLAGS, display: i as u32 + 1 })
            })
            .collect(),
        ..Default::default()
    }
}

/// Applies the complete slot set (the RPC deletes any display not listed).
pub async fn apply(ctl: &Ctl, cfgs: &[Option<SlotCfg>; SLOTS]) -> Result<()> {
    ctl.clone().set_display_configurations(request(cfgs)).await?;
    Ok(())
}

pub fn parse_display_id(get_displays: &str, slot: u32) -> Option<i32> {
    let needle = format!("multidisplay:{}\"", UNIQUE_BASE + slot);
    get_displays
        .lines()
        .find(|l| l.contains(&needle))?
        .strip_prefix("Display id ")?
        .split(':')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Android's logical display id for an emulator slot (it changes whenever a slot is recreated).
pub async fn android_display_id(adb: &Adb, slot: u32) -> Result<i32> {
    for _ in 0..40 {
        let out = adb.sh("cmd display get-displays").await.unwrap_or_default();
        if let Some(id) = parse_display_id(&out, slot) {
            return Ok(id);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("Android did not create the display for slot {slot}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_id_by_unique_id() {
        let s = "Displays:\nDisplay id 0: DisplayInfo{\"Built-in Screen\", uniqueId \"local:1\"}\n\
                 Display id 7: DisplayInfo{\"Emulator 2D Display\", displayId 7, uniqueId \"virtual:com.android.emulator.multidisplay:1234563\", x}";
        assert_eq!(parse_display_id(s, 2), Some(7));
        assert_eq!(parse_display_id(s, 1), None);
    }

    #[test]
    fn clamps_to_android_limits() {
        let c = clamp(5000, 3000, 320);
        assert!(c.w <= 3840 && c.dpi < 320);
        let c = clamp(3000, 600, 160);
        assert!(c.w * 9 <= c.h * 21);
        let c = clamp(100, 100, 240);
        assert_eq!((c.w, c.h), (480, 480));
    }
}
