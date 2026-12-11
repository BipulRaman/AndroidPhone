//! Thin, safe wrappers over the handful of Win32 calls Droidport needs.

use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_POWER_THROTTLING_STATE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_TERMINATE,
    ProcessPowerThrottling, GetExitCodeProcess, SetPriorityClass, SetProcessInformation,
    TerminateProcess,
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Offset of the Subsystem field in a PE image's optional header (same for PE32 and PE32+).
const SUBSYSTEM_OFFSET: usize = 24 + 68;
pub const SUBSYSTEM_WINDOWS: u16 = 2;
pub const SUBSYSTEM_CONSOLE: u16 = 3;

/// The running executable is the console build (`bin\droidport.exe`, made from the windowed
/// `Droidport.exe` by `install::console_twin`), so the command line is its job.
pub fn console_subsystem() -> bool {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    unsafe {
        let Ok(base) = GetModuleHandleW(None) else { return false };
        let base = base.0 as *const u8;
        let lfanew = std::ptr::read_unaligned(base.add(0x3C) as *const u32) as usize;
        std::ptr::read_unaligned(base.add(lfanew + SUBSYSTEM_OFFSET) as *const u16) == SUBSYSTEM_CONSOLE
    }
}

/// Uses the console of the program that started us (a terminal running the windowed exe with
/// command-line arguments). Returns false when there is none.
pub fn attach_parent_console() -> bool {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS).is_ok() }
}

/// An information or error message box (windowed mode has no console to print to).
pub fn message(title: &str, text: &str, error: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW};
    use windows::core::HSTRING;
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_SETFOREGROUND | if error { MB_ICONERROR } else { MB_ICONINFORMATION },
        );
    }
}

/// A Yes / No question; true for Yes.
pub fn confirm(title: &str, text: &str) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO, MessageBoxW};
    use windows::core::HSTRING;
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title), MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND) == IDYES }
}

/// Prevents long-lived children (the VM) from inheriting our console/pipe handles, which
/// would otherwise keep a calling shell's pipe open until the VM exits.
pub fn std_handles_noninheritable() {
    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    use windows::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            if let Ok(h) = GetStdHandle(id) {
                if !h.is_invalid() && !h.0.is_null() {
                    let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
                }
            }
        }
    }
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(pid: u32, access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS) -> Option<OwnedHandle> {
    unsafe { OpenProcess(access, false, pid).ok().map(OwnedHandle) }
}

pub fn process_alive(pid: u32) -> bool {
    let Some(h) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else { return false };
    let mut code = 0u32;
    unsafe { GetExitCodeProcess(h.0, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32 }
}

pub fn kill_process(pid: u32) {
    if let Some(h) = open(pid, PROCESS_TERMINATE) {
        unsafe {
            let _ = TerminateProcess(h.0, 1);
        }
    }
}

/// Waits until a process has fully exited. Its exit code is set before its mapped files are
/// released, so `process_alive` turning false is not enough before deleting files it used.
pub fn wait_exit(pid: u32, timeout: std::time::Duration) -> bool {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{PROCESS_SYNCHRONIZE, WaitForSingleObject};
    let Some(h) = open(pid, PROCESS_SYNCHRONIZE) else { return true };
    unsafe { WaitForSingleObject(h.0, timeout.as_millis().min(u32::MAX as u128) as u32) == WAIT_OBJECT_0 }
}

/// Whether `pid` is making sound right now: one of its Windows audio sessions, on any active
/// playback device, has a non-silent level. (The emulator keeps its stream open, writing
/// silence, once Android has played anything, so the session state alone says nothing.)
pub fn playing_audio(pid: u32) -> bool {
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{
        AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
        IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
    use windows::core::Interface;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else {
            return false;
        };
        let Ok(devices) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return false };
        let mut meters: Vec<IAudioMeterInformation> = Vec::new();
        for d in 0..devices.GetCount().unwrap_or(0) {
            let Ok(dev) = devices.Item(d) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(sessions) = mgr.GetSessionEnumerator() else { continue };
            for s in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(ctl) = sessions.GetSession(s) else { continue };
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                if ctl2.GetProcessId().ok() == Some(pid) && ctl.GetState().ok() == Some(AudioSessionStateActive) {
                    if let Ok(m) = ctl.cast::<IAudioMeterInformation>() {
                        meters.push(m);
                    }
                }
            }
        }
        // A few samples over ~200 ms so a quiet moment in music still counts as playing.
        for _ in 0..5 {
            if meters.iter().any(|m| m.GetPeakValue().is_ok_and(|p| p > 0.0005)) {
                return true;
            }
            if meters.is_empty() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }
}

/// Asks Windows to start this process again with `args` after a restart or update, when the user
/// has "restart apps when I sign back in" enabled; `None` cancels. This is Windows' own app
/// restart mechanism (writing a Run key instead is treated as malware persistence).
pub fn restart_after_signin(args: Option<&str>) {
    use windows::Win32::System::Recovery::{
        RESTART_NO_CRASH, RESTART_NO_HANG, RegisterApplicationRestart, UnregisterApplicationRestart,
    };
    unsafe {
        let r = match args {
            Some(a) => RegisterApplicationRestart(&windows::core::HSTRING::from(a), RESTART_NO_CRASH | RESTART_NO_HANG),
            None => UnregisterApplicationRestart(),
        };
        if let Err(e) = r {
            crate::warn!("app restart registration: {e}");
        }
    }
}

/// EcoQoS: when no Android window has focus the VM runs on efficiency cores / low clocks at
/// below-normal priority; it snaps back to full speed the moment an Android window is focused.
pub fn set_eco_qos(pid: u32, eco: bool) -> bool {
    let Some(h) = open(pid, PROCESS_SET_INFORMATION) else { return false };
    const EXECUTION_SPEED: u32 = 0x1;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: 1,
        ControlMask: EXECUTION_SPEED,
        StateMask: if eco { EXECUTION_SPEED } else { 0 },
    };
    unsafe {
        let a = SetProcessInformation(
            h.0,
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok();
        let b = SetPriorityClass(h.0, if eco { BELOW_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS })
            .is_ok();
        a && b
    }
}

/// A named, pagefile-backed shared memory section (used as the zero-copy frame channel).
pub struct SharedMem {
    handle: HANDLE,
    view: windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    pub len: usize,
    pub name: String,
}

unsafe impl Send for SharedMem {}
unsafe impl Sync for SharedMem {}

impl SharedMem {
    pub fn create(name: &str, len: usize) -> windows::core::Result<Self> {
        use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
        };
        let w = wide(name);
        unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                (len as u64 >> 32) as u32,
                len as u32,
                windows::core::PCWSTR(w.as_ptr()),
            )?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return Err(windows::core::Error::from_thread());
            }
            Ok(Self { handle, view, len, name: name.to_string() })
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.view.Value as *const u8, self.len) }
    }
}

impl Drop for SharedMem {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Memory::UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// A file-backed mapping (`file:///` transport). Coherent with the emulator's own mapping of
/// the same file; FILE_ATTRIBUTE_TEMPORARY keeps it in the cache manager instead of on disk.
pub struct FileMem {
    _file: std::fs::File,
    map: SharedMemView,
    pub len: usize,
    pub path: std::path::PathBuf,
}

struct SharedMemView {
    handle: HANDLE,
    view: windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for FileMem {}
unsafe impl Sync for FileMem {}

impl FileMem {
    pub fn create(path: &std::path::Path, len: usize) -> anyhow::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
        };
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .attributes(FILE_ATTRIBUTE_TEMPORARY)
            .share_mode(0x1 | 0x2 | 0x4)
            .open(path)?;
        file.set_len(len as u64)?;
        unsafe {
            let handle = CreateFileMappingW(
                HANDLE(file.as_raw_handle()),
                None,
                PAGE_READWRITE,
                (len as u64 >> 32) as u32,
                len as u32,
                windows::core::PCWSTR::null(),
            )?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                anyhow::bail!("MapViewOfFile failed: {}", windows::core::Error::from_thread());
            }
            Ok(Self { _file: file, map: SharedMemView { handle, view }, len, path: path.to_path_buf() })
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.map.view.Value as *const u8, self.len) }
    }

    pub fn uri(&self) -> String {
        format!("file:///{}", self.path.to_string_lossy().replace('\\', "/"))
    }
}

impl Drop for SharedMemView {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Memory::UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Drop for FileMem {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
