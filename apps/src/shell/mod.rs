//! Windows shell integration: Start Menu shortcuts with per-app taskbar identity, "Installed
//! apps" entries, window relaunch properties and APK file associations. All per-user (HKCU).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand, PKEY_AppUserModel_RelaunchDisplayNameResource,
    PKEY_AppUserModel_RelaunchIconResource,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, IPersistFile,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{IShellLinkW, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellLink};
use windows::core::{HSTRING, Interface, PWSTR};

use crate::paths;
use crate::state::{AppEntry, aumid};

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
const PROGID: &str = "Droidport.AndroidPackage";

struct PropVar(PROPVARIANT);

impl PropVar {
    fn string(s: &str) -> Self {
        let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        let mut pv = PROPVARIANT::default();
        unsafe {
            let p = CoTaskMemAlloc(w.len() * 2) as *mut u16;
            std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
            let inner = &mut *pv.Anonymous.Anonymous;
            inner.vt = VT_LPWSTR;
            inner.Anonymous.pwszVal = PWSTR(p);
        }
        PropVar(pv)
    }
}

impl Drop for PropVar {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

pub fn start_menu_dir() -> PathBuf {
    let appdata = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| paths::root());
    appdata.join(r"Microsoft\Windows\Start Menu\Programs\Android apps")
}

fn dir_of(exe: &Path) -> PathBuf {
    exe.parent().map(Path::to_path_buf).unwrap_or_else(paths::exe_dir)
}

const SELF_KEY: &str = "Droidport";

/// "Droidport" in Settings > Apps > Installed apps, so Droidport itself uninstalls like any app.
pub fn register_self(exe: &Path, size_bytes: u64) -> Result<()> {
    let key = windows_registry::CURRENT_USER.create(format!(r"{UNINSTALL_KEY}\{SELF_KEY}"))?;
    key.set_string("DisplayName", "Droidport")?;
    key.set_string("DisplayVersion", env!("CARGO_PKG_VERSION"))?;
    key.set_string("Publisher", "Droidport")?;
    key.set_string("DisplayIcon", format!("{},0", exe.display()))?;
    key.set_string("InstallLocation", dir_of(exe).display().to_string())?;
    key.set_string("UninstallString", format!("\"{}\" --uninstall", exe.display()))?;
    key.set_string("QuietUninstallString", format!("\"{}\" --uninstall --quiet", exe.display()))?;
    key.set_u32("NoModify", 1)?;
    key.set_u32("NoRepair", 1)?;
    key.set_u32("EstimatedSize", (size_bytes / 1024).min(u32::MAX as u64) as u32)?;
    Ok(())
}

pub fn unregister_self() {
    let _ = windows_registry::CURRENT_USER.remove_tree(format!(r"{UNINSTALL_KEY}\{SELF_KEY}"));
}

/// The version recorded by the installed Droidport, if any.
pub fn installed_version() -> Option<String> {
    windows_registry::CURRENT_USER.open(format!(r"{UNINSTALL_KEY}\{SELF_KEY}")).ok()?.get_string("DisplayVersion").ok()
}

/// Points shortcuts that still start an older Droidport program (`droidportw.exe` from before
/// Droidport was a single program, or a copy elsewhere) at `exe`, keeping their arguments:
/// taskbar pins and Start Menu entries alike.
pub fn retarget_links(exe: &Path) -> usize {
    com_init();
    let appdata = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_default();
    let dirs = [start_menu_dir(), appdata.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar")];
    let mut n = 0;
    for dir in dirs {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let lnk = entry.path();
            if lnk.extension().is_none_or(|e| !e.eq_ignore_ascii_case("lnk")) {
                continue;
            }
            if retarget(&lnk, exe).unwrap_or(false) {
                n += 1;
            }
        }
    }
    n
}

fn retarget(lnk: &Path, exe: &Path) -> Result<bool> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let pf: IPersistFile = link.cast()?;
        pf.Load(&HSTRING::from(lnk.as_os_str()), windows::Win32::System::Com::STGM(0))?;
        let mut buf = [0u16; 1024];
        link.GetPath(&mut buf, std::ptr::null_mut(), 0)?;
        let target = PathBuf::from(String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]));
        let name = target.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let ours = name == "droidportw.exe" || (name == "droidport.exe" && !target.exists());
        if !ours || target == exe {
            return Ok(false);
        }
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetWorkingDirectory(&HSTRING::from(dir_of(exe).as_os_str()))?;
        pf.Save(&HSTRING::from(lnk.as_os_str()), true)?;
        Ok(true)
    }
}

fn safe_file_name(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if s.is_empty() { "Android app".into() } else { s }
}

pub fn shortcut_path(app: &AppEntry) -> PathBuf {
    start_menu_dir().join(format!("{}.lnk", safe_file_name(&app.label)))
}

/// Start Menu shortcut whose AUMID matches the app window, so taskbar grouping, pinning and
/// jump-list relaunch all behave like a native app.
pub fn create_shortcut(app: &AppEntry) -> Result<PathBuf> {
    com_init();
    let dir = start_menu_dir();
    std::fs::create_dir_all(&dir)?;
    let lnk = shortcut_path(app);
    let exe = paths::gui_exe();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetArguments(&HSTRING::from(format!("launch {}", app.package)))?;
        link.SetWorkingDirectory(&HSTRING::from(dir_of(&exe).as_os_str()))?;
        link.SetDescription(&HSTRING::from(format!("{} (Android app)", app.label)))?;
        if let Some(ico) = &app.icon {
            link.SetIconLocation(&HSTRING::from(ico.as_os_str()), 0)?;
        }
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AppUserModel_ID, &PropVar::string(&aumid(&app.package)).0)?;
        store.Commit()?;
        let pf: IPersistFile = link.cast()?;
        pf.Save(&HSTRING::from(lnk.as_os_str()), true)?;
    }
    Ok(lnk)
}

/// Gives a top-level window the app's taskbar identity and relaunch command.
pub fn set_window_identity(hwnd: HWND, app: &AppEntry) -> Result<()> {
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
        store.SetValue(&PKEY_AppUserModel_ID, &PropVar::string(&aumid(&app.package)).0)?;
        let cmd = format!("\"{}\" launch {}", paths::gui_exe().display(), app.package);
        store.SetValue(&PKEY_AppUserModel_RelaunchCommand, &PropVar::string(&cmd).0)?;
        store.SetValue(&PKEY_AppUserModel_RelaunchDisplayNameResource, &PropVar::string(&app.label).0)?;
        if let Some(ico) = &app.icon {
            store.SetValue(&PKEY_AppUserModel_RelaunchIconResource, &PropVar::string(&format!("{},0", ico.display())).0)?;
        }
        store.Commit()?;
    }
    Ok(())
}

/// Entry in Settings > Apps > Installed apps, so Android apps uninstall like Windows apps.
pub fn register_uninstall(app: &AppEntry) -> Result<()> {
    let key = windows_registry::CURRENT_USER.create(format!(r"{UNINSTALL_KEY}\Droidport.{}", app.package))?;
    let exe = paths::gui_exe();
    key.set_string("DisplayName", format!("{} (Android)", app.label))?;
    key.set_string("DisplayVersion", &app.version)?;
    key.set_string("Publisher", "Android app · Droidport")?;
    key.set_string("UninstallString", format!("\"{}\" uninstall {}", exe.display(), app.package))?;
    key.set_string("QuietUninstallString", format!("\"{}\" uninstall {} --quiet", exe.display(), app.package))?;
    if let Some(ico) = &app.icon {
        key.set_string("DisplayIcon", ico.display().to_string())?;
    }
    key.set_u32("NoModify", 1)?;
    key.set_u32("NoRepair", 1)?;
    key.set_u32("EstimatedSize", (app.size_bytes / 1024).min(u32::MAX as u64) as u32)?;
    Ok(())
}

pub fn integrate(app: &AppEntry) -> Result<()> {
    create_shortcut(app).context("creating Start Menu shortcut")?;
    register_uninstall(app).context("registering uninstall entry")?;
    Ok(())
}

/// Removes the app's Start Menu shortcut and "Installed apps" entry (keeps its cached icon).
pub fn remove_shortcuts(app: &AppEntry) {
    let _ = std::fs::remove_file(shortcut_path(app));
    let _ = windows_registry::CURRENT_USER.remove_tree(format!(r"{UNINSTALL_KEY}\Droidport.{}", app.package));
}

/// Removes everything Droidport created in Windows for the app.
pub fn remove(app: &AppEntry) {
    remove_shortcuts(app);
    if let Some(ico) = &app.icon {
        let _ = std::fs::remove_file(ico);
        let _ = std::fs::remove_file(ico.with_extension("png"));
    }
}

const MANAGER_AUMID: &str = "Droidport.Manager";
const PHONE_AUMID: &str = "Droidport.Phone";
const PHONE_NAME: &str = "Android Phone";

fn manager_shortcut_path() -> PathBuf {
    start_menu_dir().join("Manage Android apps.lnk")
}

fn phone_shortcut_path() -> PathBuf {
    start_menu_dir().join(format!("{PHONE_NAME}.lnk"))
}

fn droidport_icon_path() -> Result<PathBuf> {
    let p = paths::root().join("droidport.ico");
    if !p.exists() {
        std::fs::create_dir_all(paths::root())?;
        std::fs::write(&p, crate::apk::icon::to_ico(&crate::host::ui::droidport_icon(256)))?;
    }
    Ok(p)
}

/// "Android Phone" in the Start Menu (next to the apps). It replaces the earlier "Manage Android
/// apps" entry: the manager now opens from the phone's menu and the notification-area icon.
pub fn ensure_phone_shortcut() -> Result<()> {
    let _ = std::fs::remove_file(manager_shortcut_path());
    ensure_tool_shortcut(&phone_shortcut_path(), "phone", PHONE_AUMID, "Android on this PC: a phone you can turn on and off")
}

/// Removes Droidport's own Start Menu entries.
pub fn remove_tool_shortcuts() {
    let _ = std::fs::remove_file(manager_shortcut_path());
    let _ = std::fs::remove_file(phone_shortcut_path());
}

fn ensure_tool_shortcut(lnk: &Path, args: &str, aumid: &str, description: &str) -> Result<()> {
    com_init();
    let exe = paths::gui_exe();
    // Re-create when missing or pointing at an old location of the binaries.
    if lnk.exists() {
        let current = unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let pf: IPersistFile = link.cast()?;
            pf.Load(&HSTRING::from(lnk.as_os_str()), windows::Win32::System::Com::STGM(0))?;
            let mut buf = [0u16; 1024];
            link.GetPath(&mut buf, std::ptr::null_mut(), 0)?;
            String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)])
        };
        if PathBuf::from(current) == exe {
            return Ok(());
        }
    }
    std::fs::create_dir_all(start_menu_dir())?;
    let ico = droidport_icon_path()?;
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetArguments(&HSTRING::from(args))?;
        link.SetWorkingDirectory(&HSTRING::from(dir_of(&exe).as_os_str()))?;
        link.SetDescription(&HSTRING::from(description))?;
        link.SetIconLocation(&HSTRING::from(ico.as_os_str()), 0)?;
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AppUserModel_ID, &PropVar::string(aumid).0)?;
        store.Commit()?;
        let pf: IPersistFile = link.cast()?;
        pf.Save(&HSTRING::from(lnk.as_os_str()), true)?;
    }
    Ok(())
}

/// Taskbar identity of the manager window.
pub fn set_manager_identity(hwnd: HWND) -> Result<()> {
    set_tool_identity(hwnd, MANAGER_AUMID, "manage", "Manage Android apps")
}

/// Taskbar identity of the phone window (matches its Start Menu shortcut, so pinning works).
pub fn set_phone_identity(hwnd: HWND) -> Result<()> {
    set_tool_identity(hwnd, PHONE_AUMID, "phone", PHONE_NAME)
}

fn set_tool_identity(hwnd: HWND, aumid: &str, args: &str, name: &str) -> Result<()> {
    let ico = droidport_icon_path()?;
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd)?;
        store.SetValue(&PKEY_AppUserModel_ID, &PropVar::string(aumid).0)?;
        let cmd = format!("\"{}\" {args}", paths::gui_exe().display());
        store.SetValue(&PKEY_AppUserModel_RelaunchCommand, &PropVar::string(&cmd).0)?;
        store.SetValue(&PKEY_AppUserModel_RelaunchDisplayNameResource, &PropVar::string(name).0)?;
        store.SetValue(&PKEY_AppUserModel_RelaunchIconResource, &PropVar::string(&format!("{},0", ico.display())).0)?;
        store.Commit()?;
    }
    Ok(())
}

/// Adds Droidport to "Open with" for Android packages; becomes the default handler only for
/// extensions that have no handler yet.
pub fn register_file_types() -> Result<()> {
    let exe = paths::gui_exe();
    let classes = windows_registry::CURRENT_USER.create(r"Software\Classes")?;
    let prog = classes.create(PROGID)?;
    prog.set_string("", "Android app package")?;
    prog.create("DefaultIcon")?.set_string("", format!("{},0", exe.display()))?;
    prog.create(r"shell\open")?.set_string("", "Install with Droidport")?;
    prog.create(r"shell\open\command")?.set_string("", format!("\"{}\" install \"%1\"", exe.display()))?;
    for ext in [".apk", ".xapk", ".apks", ".apkm"] {
        let k = classes.create(ext)?;
        k.create("OpenWithProgids")?.set_string(PROGID, "")?;
        if k.get_string("").map(|s| s.is_empty()).unwrap_or(true) {
            k.set_string("", PROGID)?;
        }
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(())
}

pub fn unregister_file_types() {
    let Ok(classes) = windows_registry::CURRENT_USER.create(r"Software\Classes") else { return };
    for ext in [".apk", ".xapk", ".apks", ".apkm"] {
        if let Ok(k) = classes.create(ext) {
            if k.get_string("").ok().as_deref() == Some(PROGID) {
                let _ = k.remove_value("");
            }
            if let Ok(o) = k.create("OpenWithProgids") {
                let _ = o.remove_value(PROGID);
            }
        }
    }
    let _ = classes.remove_tree(PROGID);
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

pub fn icon_path(package: &str) -> PathBuf {
    paths::apps_dir().join(format!("{package}.ico"))
}

pub fn save_icon(package: &str, img: &image::RgbaImage) -> Result<PathBuf> {
    let p = icon_path(package);
    std::fs::create_dir_all(p.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(&p, crate::apk::icon::to_ico(img))?;
    img.save(p.with_extension("png"))?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_names_are_sanitized() {
        assert_eq!(super::safe_file_name("A/B:C?"), "A_B_C_");
        assert_eq!(super::safe_file_name("  ...  "), "Android app");
        assert_eq!(super::safe_file_name("Maps."), "Maps");
    }
}
