//! Host capability probe: everything the planner needs to choose a backend and VM profile
//! on an arbitrary Windows PC (x64 / ARM64, Hyper-V on/off, GPU/no GPU, RDP, low RAM...).

use std::path::{Path, PathBuf};

use serde::Serialize;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::{
    GetNativeSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::Win32::System::Threading::{IsProcessorFeaturePresent, PF_VIRT_FIRMWARE_ENABLED};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
use windows::core::{s, w};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Arch {
    X64,
    Arm64,
    X86,
    Other,
}

#[derive(Debug, Clone, Serialize)]
pub struct Gpu {
    pub name: String,
    pub vendor_id: u32,
    pub dedicated_mb: u64,
    pub software: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SysImage {
    /// Directory relative to the SDK root, e.g. `system-images/android-35/google_apis/x86_64`.
    pub rel_dir: String,
    /// Android's API level (major).
    pub api: u32,
    /// The image's level as the SDK names it: `35`, `36.1`, `37.0`.
    pub level: String,
    pub tag: String,
    pub abi: String,
    /// ABIs the image can execute, including ones provided by binary translation.
    pub abilist: Vec<String>,
    pub native_bridge: bool,
}

/// A released SDK level (`36`, `36.1`, `37.0`) as (major, minor); `None` for previews, canaries
/// and extension variants (`37.2-beta1`, `CANARY`, `36-ext19`).
pub fn level_key(level: &str) -> Option<(u32, u32)> {
    let (major, minor) = level.split_once('.').unwrap_or((level, "0"));
    Some((major.parse().ok()?, minor.parse().ok()?))
}

#[derive(Debug, Clone, Serialize)]
pub struct Sdk {
    pub root: PathBuf,
    pub emulator_version: Option<String>,
    pub images: Vec<SysImage>,
    pub owned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostInfo {
    pub os_build: u32,
    pub os_name: String,
    pub arch: Arch,
    pub logical_cpus: u32,
    pub total_ram_mb: u64,
    pub avail_ram_mb: u64,
    pub virt_firmware: bool,
    pub hypervisor_present: bool,
    pub whpx: bool,
    pub aehd: bool,
    pub gpus: Vec<Gpu>,
    pub remote_session: bool,
    pub free_disk_mb: u64,
    pub sdks: Vec<Sdk>,
}

impl HostInfo {
    pub fn hardware_gpu(&self) -> Option<&Gpu> {
        // 0x1414 = Microsoft (Basic Render Driver / WARP / Hyper-V synthetic display).
        self.gpus.iter().find(|g| !g.software && g.vendor_id != 0x1414)
    }
}

pub fn probe() -> HostInfo {
    let (os_build, os_name) = os_version();
    HostInfo {
        os_build,
        os_name,
        arch: native_arch(),
        logical_cpus: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(2),
        total_ram_mb: memory().0,
        avail_ram_mb: memory().1,
        virt_firmware: unsafe { IsProcessorFeaturePresent(PF_VIRT_FIRMWARE_ENABLED).as_bool() },
        hypervisor_present: hypervisor_present(),
        whpx: whpx_available(),
        aehd: aehd_installed(),
        gpus: gpus(),
        remote_session: unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 },
        free_disk_mb: free_disk_mb(&crate::paths::root()),
        sdks: find_sdks(),
    }
}

fn os_version() -> (u32, String) {
    let key = windows_registry::LOCAL_MACHINE.open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let Ok(key) = key else { return (0, "Windows".into()) };
    let build: u32 = key.get_string("CurrentBuildNumber").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    let display = key.get_string("DisplayVersion").unwrap_or_default();
    let ubr = key.get_u32("UBR").unwrap_or(0);
    let family = if build >= 22000 { "Windows 11" } else { "Windows 10" };
    (build, format!("{family} {display} (build {build}.{ubr})").replace("  ", " "))
}

fn native_arch() -> Arch {
    let mut si = SYSTEM_INFO::default();
    unsafe { GetNativeSystemInfo(&mut si) };
    match unsafe { si.Anonymous.Anonymous.wProcessorArchitecture.0 } {
        9 => Arch::X64,
        12 => Arch::Arm64,
        0 => Arch::X86,
        _ => Arch::Other,
    }
}

fn memory() -> (u64, u64) {
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut m) }.is_ok() {
        (m.ullTotalPhys >> 20, m.ullAvailPhys >> 20)
    } else {
        (0, 0)
    }
}

fn hypervisor_present() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        // CPUID.1:ECX[31] is set when running under (or as root partition of) a hypervisor.
        let r = core::arch::x86_64::__cpuid(1);
        (r.ecx >> 31) & 1 == 1
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Windows Hypervisor Platform (the API the emulator uses on Hyper-V hosts). Loaded
/// dynamically because WinHvPlatform.dll only exists once the optional feature is enabled.
pub fn whpx_available() -> bool {
    type WHvGetCapability = unsafe extern "system" fn(u32, *mut core::ffi::c_void, u32, *mut u32) -> i32;
    unsafe {
        let Ok(lib) = LoadLibraryW(w!("WinHvPlatform.dll")) else { return false };
        let Some(f) = GetProcAddress(lib, s!("WHvGetCapability")) else { return false };
        let f: WHvGetCapability = std::mem::transmute(f);
        let mut present: i32 = 0;
        let mut written = 0u32;
        // WHvCapabilityCodeHypervisorPresent = 0
        let hr = f(0, &mut present as *mut _ as *mut _, 4, &mut written);
        hr >= 0 && present != 0
    }
}

fn aehd_installed() -> bool {
    ["aehd", "gvm"].iter().any(|svc| {
        windows_registry::LOCAL_MACHINE
            .open(format!(r"SYSTEM\CurrentControlSet\Services\{svc}"))
            .is_ok()
    })
}

fn gpus() -> Vec<Gpu> {
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(d) = adapter.GetDesc1() else { continue };
            let len = d.Description.iter().position(|c| *c == 0).unwrap_or(d.Description.len());
            out.push(Gpu {
                name: String::from_utf16_lossy(&d.Description[..len]),
                vendor_id: d.VendorId,
                dedicated_mb: (d.DedicatedVideoMemory as u64) >> 20,
                software: (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
            });
        }
    }
    out
}

pub fn free_disk_mb(path: &Path) -> u64 {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    let w = crate::win::wide(&probe.to_string_lossy());
    let mut free = 0u64;
    unsafe {
        let _ = GetDiskFreeSpaceExW(windows::core::PCWSTR(w.as_ptr()), Some(&mut free), None, None);
    }
    free >> 20
}

fn read_props(path: &Path) -> std::collections::HashMap<String, String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

pub fn inspect_sdk(root: &Path, owned: bool) -> Option<Sdk> {
    if !root.is_dir() {
        return None;
    }
    let emu = root.join("emulator");
    let emulator_version = if emu.join("emulator.exe").exists() {
        read_props(&emu.join("source.properties")).get("Pkg.Revision").cloned()
    } else {
        None
    };
    let mut images = Vec::new();
    let si = root.join("system-images");
    for api_dir in std::fs::read_dir(&si).into_iter().flatten().flatten() {
        for tag_dir in std::fs::read_dir(api_dir.path()).into_iter().flatten().flatten() {
            for abi_dir in std::fs::read_dir(tag_dir.path()).into_iter().flatten().flatten() {
                let dir = abi_dir.path();
                if !dir.join("system.img").exists() {
                    continue;
                }
                let sp = read_props(&dir.join("source.properties"));
                let bp = read_props(&dir.join("build.prop"));
                let abilist: Vec<String> = bp
                    .get("ro.system.product.cpu.abilist")
                    .or_else(|| bp.get("ro.product.cpu.abilist"))
                    .map(|s| s.split(',').map(str::to_string).filter(|s| !s.is_empty()).collect())
                    .unwrap_or_default();
                let native_bridge = bp
                    .get("ro.dalvik.vm.native.bridge")
                    .is_some_and(|v| v != "0" && !v.is_empty());
                let rel = dir.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
                let level = api_dir.file_name().to_string_lossy().trim_start_matches("android-").to_string();
                let api = sp
                    .get("AndroidVersion.ApiLevel")
                    .and_then(|v| v.split('.').next()?.parse().ok())
                    .or_else(|| level_key(&level).map(|k| k.0))
                    .unwrap_or(0);
                images.push(SysImage {
                    rel_dir: rel,
                    api,
                    level,
                    tag: sp.get("SystemImage.TagId").cloned().unwrap_or_default(),
                    abi: sp.get("SystemImage.Abi").cloned().unwrap_or_default(),
                    abilist,
                    native_bridge,
                });
            }
        }
    }
    images.sort_by_key(|i| std::cmp::Reverse(level_key(&i.level).unwrap_or((i.api, 0))));
    Some(Sdk { root: root.to_path_buf(), emulator_version, images, owned })
}

pub fn find_sdks() -> Vec<Sdk> {
    let mut roots: Vec<(PathBuf, bool)> = vec![(crate::paths::sdk_dir(), true)];
    for var in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Ok(v) = std::env::var(var) {
            roots.push((PathBuf::from(v), false));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        roots.push((PathBuf::from(local).join("Android").join("Sdk"), false));
    }
    let mut seen = std::collections::HashSet::new();
    roots
        .into_iter()
        .filter(|(p, _)| seen.insert(p.to_string_lossy().to_lowercase()))
        .filter_map(|(p, owned)| inspect_sdk(&p, owned))
        .collect()
}
