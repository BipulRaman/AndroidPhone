//! Turns a `HostInfo` into a concrete, explainable plan: which backend, which runtime image,
//! how big a VM, and what (if anything) the user has to fix first.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::probe::{Arch, HostInfo, Sdk, SysImage, level_key};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    /// Local Android VM (Android Emulator engine, WHPX/AEHD accelerated).
    Vm,
    /// A real Android device over ADB, one scrcpy virtual display per app.
    Device,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Store {
    /// Google Play (Play Store + Play Services). Best app compatibility.
    #[default]
    Play,
    /// AOSP + Google APIs, no Play Store. Lighter; sideload APKs or use F-Droid.
    Open,
}

impl Store {
    pub fn tag(self) -> &'static str {
        match self {
            Store::Play => "google_apis_playstore",
            Store::Open => "google_apis",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmProfile {
    pub memory_mb: u32,
    pub cores: u32,
    pub gpu: String,
    pub data_gb: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Runtime {
    pub sdk_root: PathBuf,
    pub image_rel_dir: String,
    pub api: u32,
    /// The image's SDK level (`35`, `37.0`); empty in states saved before it was recorded.
    #[serde(default)]
    pub level: String,
    pub tag: String,
    pub abi: String,
    pub abilist: Vec<String>,
}

impl Runtime {
    /// "Android 17 with Google Play" style description.
    pub fn describe(&self) -> String {
        let store = if self.tag.contains("playstore") { "with Google Play" } else { "without Google Play" };
        format!("Android {} (API {}) {store}", android_version(self.api), if self.level.is_empty() { self.api.to_string() } else { self.level.clone() })
    }
}

/// Marketing version for an API level (API 35 = Android 15, ..., API 37 = Android 17).
pub fn android_version(api: u32) -> String {
    match api {
        30 => "11".into(),
        31 | 32 => "12".into(),
        33 => "13".into(),
        34 => "14".into(),
        a if a >= 35 => (a - 20).to_string(),
        a => format!("API {a}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Severity {
    Blocker,
    Warning,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Issue {
    pub severity: Severity,
    pub message: String,
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub backend: Backend,
    pub profile: VmProfile,
    /// An already-installed runtime that satisfies the plan (no download needed).
    pub runtime: Option<Runtime>,
    pub issues: Vec<Issue>,
    /// The CPU supports virtualization but the "Windows Hypervisor Platform" feature is off;
    /// setup can turn it on (administrator approval + restart).
    pub hypervisor_feature_missing: bool,
}

impl Plan {
    pub fn ready(&self) -> bool {
        !self.issues.iter().any(|i| i.severity == Severity::Blocker)
    }
}

pub fn profile_for(host: &HostInfo) -> VmProfile {
    let ram = host.total_ram_mb;
    let memory_mb = if ram < 6 * 1024 {
        2048
    } else if ram < 10 * 1024 {
        3072
    } else if ram < 14 * 1024 {
        6144
    } else {
        8192
    };
    let cores = (host.logical_cpus / 2).clamp(2, 4);
    // Host GPU rendering needs a real adapter on the interactive console; RDP sessions and
    // VMs without a GPU get the CPU-based SwiftShader renderer instead.
    let gpu = if host.remote_session || host.hardware_gpu().is_none() {
        "swiftshader_indirect"
    } else {
        "host"
    };
    // Storage is a sparse disk: it takes space on the PC only as the phone fills up.
    VmProfile { memory_mb, cores, gpu: gpu.into(), data_gb: 16 }
}

/// The Android Emulator runs at most this many virtual processors (it lowers larger values).
pub const MAX_CORES: u32 = 6;

/// What the phone's memory, processors and storage can be set to on this PC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigChoices {
    pub memory_mb: Vec<u32>,
    pub cores: Vec<u32>,
    pub data_gb: Vec<u32>,
}

/// Memory always leaves Windows at least 4 GB; processors stay within the PC's count and the
/// emulator's limit. The current values are always offered, so a profile from another PC can
/// be kept.
pub fn config_choices(total_ram_mb: u64, logical_cpus: u32, current: &VmProfile) -> ConfigChoices {
    let fits = |mb: u32| mb as u64 + 4096 <= total_ram_mb.max(6144);
    let mut memory_mb: Vec<u32> = [2, 3, 4, 6, 8, 12, 16].into_iter().map(|gb| gb * 1024).filter(|mb| fits(*mb)).collect();
    let max_cores = logical_cpus.clamp(2, MAX_CORES);
    let mut cores: Vec<u32> = [2, 3, 4, 6].into_iter().filter(|c| *c <= max_cores).collect();
    let mut data_gb: Vec<u32> = vec![8, 16, 32, 64, 128];
    let current_cores = current.cores.min(MAX_CORES);
    for (list, cur) in [(&mut memory_mb, current.memory_mb), (&mut cores, current_cores), (&mut data_gb, current.data_gb)] {
        if !list.contains(&cur) {
            list.push(cur);
            list.sort_unstable();
        }
    }
    ConfigChoices { memory_mb, cores, data_gb }
}

fn image_score(img: &SysImage, store: Store) -> Option<i64> {
    if img.abi != "x86_64" || img.api < 30 || img.tag.contains("ps16k") {
        return None;
    }
    let tag_score = match (img.tag.as_str(), store) {
        (t, s) if t == s.tag() => 2000,
        ("google_apis_playstore", Store::Open) | ("google_apis", Store::Play) => 1000,
        ("default", _) => 500,
        _ => return None,
    };
    // ARM apps need the image's binary translation; then the newest released Android.
    let bridge = if img.native_bridge { 10_000 } else { 0 };
    let (major, minor) = level_key(&img.level).unwrap_or((img.api, 0));
    Some(bridge + tag_score + (major * 10 + minor.min(9)) as i64)
}

/// Picks the best usable installed runtime (an SDK that has both the emulator and a suitable
/// image), preferring our own SDK, then any developer SDK on the machine (read-only reuse).
pub fn pick_runtime(sdks: &[Sdk], store: Store) -> Option<Runtime> {
    let mut best: Option<(i64, Runtime)> = None;
    for sdk in sdks.iter().filter(|s| s.emulator_version.is_some()) {
        for img in &sdk.images {
            let Some(mut score) = image_score(img, store) else { continue };
            if sdk.owned {
                score += 5;
            }
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((
                    score,
                    Runtime {
                        sdk_root: sdk.root.clone(),
                        image_rel_dir: img.rel_dir.clone(),
                        api: img.api,
                        level: img.level.clone(),
                        tag: img.tag.clone(),
                        abi: img.abi.clone(),
                        abilist: img.abilist.clone(),
                    },
                ));
            }
        }
    }
    best.map(|(_, r)| r)
}

/// The runtime for the `tag` image at Android `level` in `sdk`, if it is installed there and
/// the SDK has an emulator.
pub fn runtime_in(sdk: &Sdk, tag: &str, level: &str) -> Option<Runtime> {
    sdk.emulator_version.as_ref()?;
    let img = sdk.images.iter().find(|i| i.tag == tag && i.level == level && i.abi == "x86_64")?;
    Some(Runtime {
        sdk_root: sdk.root.clone(),
        image_rel_dir: img.rel_dir.clone(),
        api: img.api,
        level: img.level.clone(),
        tag: img.tag.clone(),
        abi: img.abi.clone(),
        abilist: img.abilist.clone(),
    })
}

pub fn plan(host: &HostInfo, store: Store) -> Plan {
    let mut issues = Vec::new();
    let profile = profile_for(host);
    let mut backend = Backend::Vm;
    let mut hypervisor_feature_missing = false;

    match host.arch {
        Arch::X64 => {
            let accel = host.whpx || (host.aehd && !host.hypervisor_present);
            if !accel {
                backend = Backend::Device;
                if !host.virt_firmware && !host.hypervisor_present {
                    issues.push(Issue {
                        severity: Severity::Blocker,
                        message: "CPU virtualization (Intel VT-x / AMD-V) is turned off in this PC's firmware, so the Android VM cannot run.".into(),
                        fix: Some("Restart into UEFI/BIOS setup, enable 'Intel Virtualization Technology' (Intel) or 'SVM Mode' (AMD), then run `droidport setup` again.".into()),
                    });
                } else {
                    hypervisor_feature_missing = true;
                    issues.push(Issue {
                        severity: Severity::Blocker,
                        message: "The Windows feature 'Windows Hypervisor Platform' is not enabled.".into(),
                        fix: Some("Run `droidport setup` and accept enabling it (one administrator approval and a restart), then run `droidport setup` again.".into()),
                    });
                }
            }
        }
        Arch::Arm64 => {
            backend = Backend::Device;
            issues.push(Issue {
                severity: Severity::Blocker,
                message: "Windows on ARM is not supported yet: Google does not publish the Android VM engine for ARM64 Windows.".into(),
                fix: Some("Use an x64 (Intel/AMD) Windows PC. Running apps on a connected Android phone is planned.".into()),
            });
        }
        Arch::X86 | Arch::Other => {
            backend = Backend::Device;
            issues.push(Issue {
                severity: Severity::Blocker,
                message: "32-bit Windows cannot run the Android VM.".into(),
                fix: Some("Use 64-bit Windows 10 or 11 on an x64 PC.".into()),
            });
        }
    }

    let runtime = if backend == Backend::Vm { pick_runtime(&host.sdks, store) } else { None };

    if backend == Backend::Vm {
        if host.total_ram_mb < 4 * 1024 {
            issues.push(Issue {
                severity: Severity::Warning,
                message: format!("Only {} MB of RAM; Android apps will be slow.", host.total_ram_mb),
                fix: Some("Close other applications; Droidport limits the VM to 2 GB on this PC.".into()),
            });
        }
        // Measured: emulator 1.1 GB + Android image 3.6 GB (+1.8 GB zip while extracting), and the
        // VM's data disk (~2 GB, grows with apps) + a RAM snapshot as large as the VM's memory.
        let vm_mb = profile.memory_mb as u64 + 3 * 1024;
        let need_mb = if runtime.is_some() { vm_mb } else { vm_mb + 7 * 1024 };
        if host.free_disk_mb < need_mb {
            issues.push(Issue {
                severity: Severity::Blocker,
                message: format!(
                    "Not enough free disk space at {} ({:.1} GB free, {:.1} GB needed).",
                    crate::paths::root().display(),
                    host.free_disk_mb as f64 / 1024.0,
                    need_mb as f64 / 1024.0
                ),
                fix: Some("Free up disk space, or set the DROIDPORT_HOME environment variable to a folder on a larger drive.".into()),
            });
        }
        if profile.gpu != "host" {
            issues.push(Issue {
                severity: Severity::Info,
                message: if host.remote_session {
                    "Remote Desktop session detected: using CPU rendering (SwiftShader).".into()
                } else {
                    "No hardware GPU found: using CPU rendering (SwiftShader).".into()
                },
                fix: None,
            });
        }
        if runtime.is_none() {
            issues.push(Issue {
                severity: Severity::Info,
                message: format!(
                    "No Android runtime installed yet; `droidport setup` downloads the Android VM engine and the newest Android ({}) image (~2.5 GB).",
                    store.tag()
                ),
                fix: Some("Run `droidport setup`.".into()),
            });
        }
    }

    Plan { backend, profile, runtime, issues, hypervisor_feature_missing }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_with_ram(total_ram_mb: u64) -> HostInfo {
        HostInfo {
            os_build: 26100,
            os_name: "Windows 11".into(),
            arch: Arch::X64,
            logical_cpus: 8,
            total_ram_mb,
            avail_ram_mb: total_ram_mb / 2,
            virt_firmware: true,
            hypervisor_present: true,
            whpx: true,
            aehd: false,
            gpus: vec![],
            remote_session: false,
            free_disk_mb: 100 * 1024,
            sdks: vec![],
        }
    }

    #[test]
    fn profile_defaults_to_8gb_when_host_has_enough_ram() {
        assert_eq!(profile_for(&host_with_ram(4 * 1024)).memory_mb, 2048);
        assert_eq!(profile_for(&host_with_ram(8 * 1024)).memory_mb, 3072);
        assert_eq!(profile_for(&host_with_ram(12 * 1024)).memory_mb, 6144);
        assert_eq!(profile_for(&host_with_ram(15_600)).memory_mb, 8192, "16 GB PC with iGPU carveout");
        assert_eq!(profile_for(&host_with_ram(16 * 1024)).memory_mb, 8192);
        assert_eq!(profile_for(&host_with_ram(32 * 1024)).memory_mb, 8192);
    }

    #[test]
    fn config_choices_fit_the_pc_and_keep_current_values() {
        let current = VmProfile { memory_mb: 4096, cores: 4, gpu: "host".into(), data_gb: 8 };
        // 8 GB PC, 4 threads: Windows keeps 4 GB; no more processors than the PC has.
        let c = config_choices(8 * 1024, 4, &current);
        assert_eq!(c.memory_mb, vec![2048, 3072, 4096]);
        assert_eq!(c.cores, vec![2, 3, 4]);
        // A profile from a bigger PC is still offered (and can be lowered).
        let big = VmProfile { memory_mb: 12 * 1024, cores: 6, gpu: "host".into(), data_gb: 24 };
        let c = config_choices(8 * 1024, 4, &big);
        assert_eq!(c.memory_mb.last(), Some(&(12 * 1024)));
        assert_eq!(c.cores.last(), Some(&6));
        assert!(c.data_gb.contains(&24) && c.data_gb.windows(2).all(|w| w[0] < w[1]));
        // 64 GB, 16-thread PC: up to the 16 GB cap, and never more processors than the
        // emulator runs (it silently lowers 8 to 6).
        let c = config_choices(64 * 1024, 16, &VmProfile { cores: 8, ..current.clone() });
        assert_eq!(c.memory_mb.last(), Some(&(16 * 1024)));
        assert_eq!(c.cores, vec![2, 3, 4, 6]);
    }

    fn img(level: &str, tag: &str, bridge: bool) -> SysImage {
        SysImage {
            rel_dir: format!("system-images/android-{level}/{tag}/x86_64"),
            api: crate::probe::level_key(level).unwrap().0,
            level: level.into(),
            tag: tag.into(),
            abi: "x86_64".into(),
            abilist: vec![],
            native_bridge: bridge,
        }
    }

    fn sdk(images: Vec<SysImage>, owned: bool) -> Sdk {
        Sdk { root: PathBuf::from(if owned { "own" } else { "dev" }), emulator_version: Some("37".into()), images, owned }
    }

    #[test]
    fn prefers_translation_capable_image_matching_store() {
        let sdks = vec![sdk(
            vec![
                img("36", "google_apis", false),
                img("35", "google_apis_playstore", true),
                img("35", "google_apis", true),
                img("37", "google_apis_ps16k", true),
            ],
            false,
        )];
        let r = pick_runtime(&sdks, Store::Play).unwrap();
        assert_eq!((r.api, r.tag.as_str()), (35, "google_apis_playstore"));
        let r = pick_runtime(&sdks, Store::Open).unwrap();
        assert_eq!((r.api, r.tag.as_str()), (35, "google_apis"));
    }

    #[test]
    fn prefers_the_newest_android_of_the_store() {
        let sdks = vec![sdk(
            vec![img("35", "google_apis", true), img("36.1", "google_apis_playstore", true), img("37.0", "google_apis_playstore", true)],
            false,
        )];
        let r = pick_runtime(&sdks, Store::Play).unwrap();
        assert_eq!((r.level.as_str(), r.tag.as_str()), ("37.0", "google_apis_playstore"));
        assert_eq!(r.describe(), "Android 17 (API 37.0) with Google Play");
    }

    #[test]
    fn sdk_without_emulator_is_ignored() {
        let mut s = sdk(vec![img("35", "google_apis", true)], false);
        s.emulator_version = None;
        assert!(pick_runtime(&[s], Store::Open).is_none());
    }
}
