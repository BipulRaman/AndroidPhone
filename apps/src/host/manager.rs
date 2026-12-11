//! "Manage Android apps" window: every Android app in one native list, with install (button,
//! Ctrl+O, or dragging .apk/.apks/.xapk/.apkm files onto the window), open, uninstall and Start
//! Menu integration. Runs on the broker's UI thread; all work happens in the broker.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_WINDOW, CreateFontIndirectW, DeleteObject, GetMonitorInfoW, GetSysColorBrush, HDC, HFONT,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, SetBkMode, TRANSPARENT,
};
use windows::Win32::System::ApplicationInstallationAndServicing::{ACTCTXW, ActivateActCtx, CreateActCtxW};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_CENTERIMAGE, SS_ENDELLIPSIS, SS_LEFTNOWORDWRAP};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetKeyState, SetFocus, VK_CONTROL, VK_DELETE, VK_F5};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST,
    FOS_FORCEFILESYSTEM, FileOpenDialog, HDROP, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::ui;

const ID_INSTALL: usize = 101;
const ID_OPEN: usize = 102;
const ID_UNINSTALL: usize = 103;
const ID_START: usize = 104;
const ID_REFRESH: usize = 105;
const ID_LIST: usize = 200;

static OPEN: AtomicBool = AtomicBool::new(false);

/// One app in the list. Built by the broker from its registry and Android's package list.
#[derive(Debug, Clone)]
pub struct Row {
    pub package: String,
    pub label: String,
    pub version: String,
    pub size_bytes: u64,
    pub icon: Option<PathBuf>,
    /// Has a Start Menu entry.
    pub in_start: bool,
    /// Part of the Android image (Play Store, Settings, ...): can't be uninstalled.
    pub system: bool,
    /// Installed through Droidport but no longer in Android; opening it reinstalls it from the
    /// kept installer.
    pub missing: bool,
}

struct Mgr {
    hwnd: HWND,
    list: HWND,
    buttons: [HWND; 5],
    status: HWND,
    progress: HWND,
    font: HFONT,
    images: HIMAGELIST,
    icon_px: i32,
    icons: HashMap<String, (Option<PathBuf>, i32)>,
    rows: Vec<Row>,
    dpi: u32,
    marquee: bool,
}

thread_local! {
    static MGR: RefCell<Option<Mgr>> = const { RefCell::new(None) };
}

/// Runs `f` with the manager state unless it is already borrowed (re-entrant notification).
fn with<R>(f: impl FnOnce(&mut Mgr) -> R) -> Option<R> {
    MGR.with(|m| m.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scale(v: i32, dpi: u32) -> i32 {
    v * dpi as i32 / 96
}

/// Turns on the Windows "visual styles" (themed buttons, Explorer-style list) for controls
/// created on this thread. Needs no resource compiler: the manifest is written at runtime.
pub(super) fn enable_visual_styles() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
      processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
  </dependentAssembly></dependency>
</assembly>"#;
        let path = crate::paths::cache_dir().join("comctl6.manifest");
        if std::fs::write(&path, MANIFEST).is_err() {
            return;
        }
        let src = wide(&path.to_string_lossy());
        unsafe {
            let ctx = ACTCTXW {
                cbSize: std::mem::size_of::<ACTCTXW>() as u32,
                lpSource: PCWSTR(src.as_ptr()),
                ..Default::default()
            };
            if let Ok(h) = CreateActCtxW(&ctx) {
                let mut cookie = 0usize;
                let _ = ActivateActCtx(Some(h), &mut cookie);
            }
            let icc = INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: INITCOMMONCONTROLSEX_ICC(
                    ICC_LISTVIEW_CLASSES.0 | ICC_PROGRESS_CLASS.0 | ICC_STANDARD_CLASSES.0 | ICC_BAR_CLASSES.0,
                ),
            };
            let _ = InitCommonControlsEx(&icc);
        }
    });
}

pub(super) fn message_font(dpi: u32) -> HFONT {
    unsafe {
        let mut ncm = NONCLIENTMETRICSW { cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            ncm.cbSize,
            Some(&mut ncm as *mut _ as *mut _),
            0,
            dpi,
        );
        CreateFontIndirectW(&ncm.lfMessageFont)
    }
}

fn new_image_list(px: i32) -> HIMAGELIST {
    unsafe {
        let il = ImageList_Create(px, px, IMAGELIST_CREATION_FLAGS(ILC_COLOR32.0 | ILC_MASK.0), 16, 16);
        if let Some(icon) = ui::icon_from_rgba(&image::imageops::resize(
            &ui::droidport_icon(256),
            px as u32,
            px as u32,
            image::imageops::FilterType::Lanczos3,
        )) {
            ImageList_ReplaceIcon(il, -1, icon);
            let _ = DestroyIcon(icon);
        }
        il
    }
}

fn child(class: PCWSTR, text: &str, style: u32, id: usize, parent: HWND, font: HFONT) -> HWND {
    unsafe {
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &HSTRING::from(text),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
            0,
            0,
            10,
            10,
            Some(parent),
            Some(HMENU(id as *mut _)),
            GetModuleHandleW(None).ok().map(|m| m.into()),
            None,
        )
        .unwrap_or_default();
        SendMessageW(h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        h
    }
}

fn add_column(list: HWND, index: i32, title: &str, width: i32, right: bool) {
    let mut text = wide(title);
    let col = LVCOLUMNW {
        mask: LVCOLUMNW_MASK(LVCF_TEXT.0 | LVCF_WIDTH.0 | LVCF_FMT.0),
        fmt: if right { LVCFMT_RIGHT } else { LVCOLUMNW_FORMAT(0) },
        cx: width,
        pszText: PWSTR(text.as_mut_ptr()),
        ..Default::default()
    };
    unsafe {
        SendMessageW(list, LVM_INSERTCOLUMNW, Some(WPARAM(index as usize)), Some(LPARAM(&col as *const _ as isize)));
    }
}

fn set_columns(list: HWND, dpi: u32) {
    for (i, w) in [250, 120, 80, 90, 260].iter().enumerate() {
        unsafe {
            SendMessageW(list, LVM_SETCOLUMNWIDTH, Some(WPARAM(i)), Some(LPARAM(scale(*w, dpi) as isize)));
        }
    }
}

/// Opens the manager (or brings it to the front). Returns true when a new window was created.
pub fn show() -> bool {
    if let Some(h) = with(|m| m.hwnd) {
        unsafe {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            let _ = SetForegroundWindow(h);
        }
        return false;
    }
    enable_visual_styles();
    register_class();
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;
        let (w, h) = (scale(860, dx).min(work.right - work.left), scale(560, dx).min(work.bottom - work.top));
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.top + (work.bottom - work.top - h) / 2;
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_CONTROLPARENT | WS_EX_APPWINDOW,
            w!("DroidportManager"),
            w!("Android apps — Droidport"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            GetModuleHandleW(None).ok().map(|m| m.into()),
            None,
        ) else {
            return false;
        };
        let dpi = GetDpiForWindow(hwnd).max(96);
        let font = message_font(dpi);
        let push = WS_TABSTOP.0 | BS_PUSHBUTTON as u32;
        let buttons = [
            child(w!("BUTTON"), "Install APK…", push, ID_INSTALL, hwnd, font),
            child(w!("BUTTON"), "Open", push, ID_OPEN, hwnd, font),
            child(w!("BUTTON"), "Uninstall", push, ID_UNINSTALL, hwnd, font),
            child(w!("BUTTON"), "Add to Start", push, ID_START, hwnd, font),
            child(w!("BUTTON"), "Refresh", push, ID_REFRESH, hwnd, font),
        ];
        let list = child(
            WC_LISTVIEWW,
            "",
            WS_TABSTOP.0 | LVS_REPORT | LVS_SHOWSELALWAYS | LVS_SINGLESEL,
            ID_LIST,
            hwnd,
            font,
        );
        let _ = SetWindowTheme(list, w!("Explorer"), PCWSTR::null());
        let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
        SendMessageW(list, LVM_SETEXTENDEDLISTVIEWSTYLE, Some(WPARAM(ex as usize)), Some(LPARAM(ex as isize)));
        let icon_px = scale(32, dpi);
        let images = new_image_list(icon_px);
        SendMessageW(list, LVM_SETIMAGELIST, Some(WPARAM(LVSIL_SMALL as usize)), Some(LPARAM(images.0 as isize)));
        for (i, (title, right)) in
            [("Name", false), ("Version", false), ("Size", true), ("Start Menu", false), ("Package", false)].iter().enumerate()
        {
            add_column(list, i as i32, title, 100, *right);
        }
        set_columns(list, dpi);
        let status = child(
            w!("STATIC"),
            "Loading…",
            SS_LEFTNOWORDWRAP.0 | SS_CENTERIMAGE.0 | SS_ENDELLIPSIS.0,
            0,
            hwnd,
            font,
        );
        let progress = child(PROGRESS_CLASSW, "", 0, 0, hwnd, font);
        let _ = ShowWindow(progress, SW_HIDE);

        // Window icons and a taskbar identity of its own.
        let big = ui::icon_from_rgba(&image::imageops::resize(
            &ui::droidport_icon(256),
            scale(32, dpi) as u32,
            scale(32, dpi) as u32,
            image::imageops::FilterType::Lanczos3,
        ));
        let small = ui::icon_from_rgba(&image::imageops::resize(
            &ui::droidport_icon(256),
            scale(16, dpi) as u32,
            scale(16, dpi) as u32,
            image::imageops::FilterType::Lanczos3,
        ));
        for (kind, icon) in [(ICON_BIG, big), (ICON_SMALL, small)] {
            if let Some(i) = icon {
                SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(i.0 as isize)));
            }
        }
        let _ = crate::shell::set_manager_identity(hwnd);
        DragAcceptFiles(hwnd, true);

        MGR.with(|m| {
            *m.borrow_mut() = Some(Mgr {
                hwnd,
                list,
                buttons,
                status,
                progress,
                font,
                images,
                icon_px,
                icons: HashMap::new(),
                rows: Vec::new(),
                dpi,
                marquee: false,
            })
        });
        OPEN.store(true, Ordering::Relaxed);
        layout();
        update_buttons();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(list));
    }
    true
}

fn register_class() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None).unwrap_or_default().into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("DroidportManager"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

fn layout() {
    let Some((hwnd, list, buttons, status, progress, dpi)) =
        with(|m| (m.hwnd, m.list, m.buttons, m.status, m.progress, m.dpi))
    else {
        return;
    };
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let s = |v: i32| scale(v, dpi);
    let (cw, ch) = (rc.right, rc.bottom);
    let (pad, bh, gap) = (s(12), s(32), s(8));
    let widths = [s(128), s(84), s(100), s(150), s(96)];
    unsafe {
        let mut x = pad;
        for (i, b) in buttons.iter().enumerate().take(4) {
            let _ = MoveWindow(*b, x, pad, widths[i], bh, true);
            x += widths[i] + gap;
        }
        let _ = MoveWindow(buttons[4], cw - pad - widths[4], pad, widths[4], bh, true);
        let top = pad + bh + gap;
        let status_h = s(26);
        let bottom = ch - pad - status_h;
        let _ = MoveWindow(list, pad, top, (cw - 2 * pad).max(1), (bottom - gap - top).max(1), true);
        let pw = s(200);
        let _ = MoveWindow(status, pad, bottom, (cw - 3 * pad - pw).max(1), status_h, true);
        let _ = MoveWindow(progress, cw - pad - pw, bottom + (status_h - s(14)) / 2, pw, s(14), true);
    }
}

fn selected_index(list: HWND) -> Option<usize> {
    let i = unsafe { SendMessageW(list, LVM_GETNEXTITEM, Some(WPARAM(usize::MAX)), Some(LPARAM(LVNI_SELECTED as isize))) };
    (i.0 >= 0).then_some(i.0 as usize)
}

fn selected() -> Option<Row> {
    with(|m| selected_index(m.list).and_then(|i| m.rows.get(i).cloned())).flatten()
}

fn update_buttons() {
    let Some((buttons, row)) = with(|m| (m.buttons, selected_index(m.list).and_then(|i| m.rows.get(i).cloned()))) else {
        return;
    };
    unsafe {
        let _ = EnableWindow(buttons[1], row.is_some());
        let _ = EnableWindow(buttons[2], row.as_ref().is_some_and(|r| !r.system));
        let _ = EnableWindow(buttons[3], row.is_some());
        let label = if row.as_ref().is_some_and(|r| r.in_start) { "Remove from Start" } else { "Add to Start" };
        let _ = SetWindowTextW(buttons[3], &HSTRING::from(label));
    }
}

fn icon_index(m: &mut Mgr, row: &Row) -> i32 {
    if let Some((path, idx)) = m.icons.get(&row.package) {
        if *path == row.icon {
            return *idx;
        }
    }
    let idx = row
        .icon
        .as_ref()
        .and_then(|p| unsafe {
            let h = LoadImageW(None, &HSTRING::from(p.as_os_str()), IMAGE_ICON, m.icon_px, m.icon_px, LR_LOADFROMFILE).ok()?;
            let icon = HICON(h.0);
            let i = ImageList_ReplaceIcon(m.images, -1, icon);
            let _ = DestroyIcon(icon);
            (i >= 0).then_some(i)
        })
        .unwrap_or(0);
    m.icons.insert(row.package.clone(), (row.icon.clone(), idx));
    idx
}

/// Replaces the list contents, keeping (or setting) the selection.
pub fn set_rows(rows: Vec<Row>, select: Option<String>) {
    let Some((list, items, keep)) = with(|m| {
        let keep = select.clone().or_else(|| selected_index(m.list).and_then(|i| m.rows.get(i)).map(|r| r.package.clone()));
        let items: Vec<(Vec<Vec<u16>>, i32)> = rows
            .iter()
            .map(|r| {
                let size = if r.size_bytes == 0 { String::new() } else { crate::sdk::human(r.size_bytes) };
                let start = if r.in_start { "Yes" } else { "" };
                let version = if r.missing { "Missing in Android (Open restores it)" } else { r.version.as_str() };
                let cols = [r.label.as_str(), version, size.as_str(), start, r.package.as_str()];
                (cols.iter().map(|c| wide(c)).collect(), icon_index(m, r))
            })
            .collect();
        m.rows = rows;
        (m.list, items, keep)
    }) else {
        return;
    };
    unsafe {
        SendMessageW(list, WM_SETREDRAW, Some(WPARAM(0)), None);
        SendMessageW(list, LVM_DELETEALLITEMS, None, None);
        for (i, (mut cols, image)) in items.into_iter().enumerate() {
            let item = LVITEMW {
                mask: LIST_VIEW_ITEM_FLAGS(LVIF_TEXT.0 | LVIF_IMAGE.0),
                iItem: i as i32,
                pszText: PWSTR(cols[0].as_mut_ptr()),
                iImage: image,
                ..Default::default()
            };
            SendMessageW(list, LVM_INSERTITEMW, None, Some(LPARAM(&item as *const _ as isize)));
            for (sub, text) in cols.iter_mut().enumerate().skip(1) {
                let si = LVITEMW { iSubItem: sub as i32, pszText: PWSTR(text.as_mut_ptr()), ..Default::default() };
                SendMessageW(list, LVM_SETITEMTEXTW, Some(WPARAM(i)), Some(LPARAM(&si as *const _ as isize)));
            }
        }
        let idx = with(|m| keep.and_then(|p| m.rows.iter().position(|r| r.package == p))).flatten();
        if let Some(i) = idx {
            let st = LVITEMW {
                stateMask: LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0),
                state: LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0),
                ..Default::default()
            };
            SendMessageW(list, LVM_SETITEMSTATE, Some(WPARAM(i)), Some(LPARAM(&st as *const _ as isize)));
            SendMessageW(list, LVM_ENSUREVISIBLE, Some(WPARAM(i)), Some(LPARAM(0)));
        }
        SendMessageW(list, WM_SETREDRAW, Some(WPARAM(1)), None);
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(list), None, true);
    }
    update_buttons();
}

/// Status line text; `progress`: None = no bar, Some(None) = busy (marquee), Some(Some(f)) = f.
pub fn set_status(text: &str, progress: Option<Option<f32>>) {
    let Some((status, bar, marquee)) = with(|m| (m.status, m.progress, m.marquee)) else { return };
    unsafe {
        let _ = SetWindowTextW(status, &HSTRING::from(text));
        match progress {
            None => {
                let _ = ShowWindow(bar, SW_HIDE);
            }
            Some(None) => {
                if !marquee {
                    let style = GetWindowLongW(bar, GWL_STYLE);
                    SetWindowLongW(bar, GWL_STYLE, style | PBS_MARQUEE as i32);
                    SendMessageW(bar, PBM_SETMARQUEE, Some(WPARAM(1)), Some(LPARAM(30)));
                    with(|m| m.marquee = true);
                }
                let _ = ShowWindow(bar, SW_SHOW);
            }
            Some(Some(f)) => {
                if marquee {
                    SendMessageW(bar, PBM_SETMARQUEE, Some(WPARAM(0)), Some(LPARAM(0)));
                    let style = GetWindowLongW(bar, GWL_STYLE);
                    SetWindowLongW(bar, GWL_STYLE, style & !(PBS_MARQUEE as i32));
                    with(|m| m.marquee = false);
                }
                SendMessageW(bar, PBM_SETRANGE32, Some(WPARAM(0)), Some(LPARAM(1000)));
                SendMessageW(bar, PBM_SETPOS, Some(WPARAM((f.clamp(0.0, 1.0) * 1000.0) as usize)), None);
                let _ = ShowWindow(bar, SW_SHOW);
            }
        }
    }
}

fn owner() -> HWND {
    with(|m| m.hwnd).unwrap_or_default()
}

pub fn error_box(title: &str, text: &str) {
    unsafe {
        MessageBoxW(Some(owner()), &HSTRING::from(text), &HSTRING::from(title), MB_OK | MB_ICONERROR);
    }
}

pub(super) fn pick_files(owner: HWND) -> Vec<PathBuf> {
    let mut out = Vec::new();
    unsafe {
        let Ok(dlg) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) else {
            return out;
        };
        let filters = [
            COMDLG_FILTERSPEC { pszName: w!("Android apps (*.apk, *.apks, *.xapk, *.apkm)"), pszSpec: w!("*.apk;*.apks;*.xapk;*.apkm") },
            COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") },
        ];
        let _ = dlg.SetFileTypes(&filters);
        let _ = dlg.SetTitle(w!("Install Android apps"));
        if let Ok(o) = dlg.GetOptions() {
            let _ = dlg.SetOptions(FILEOPENDIALOGOPTIONS(
                o.0 | FOS_ALLOWMULTISELECT.0 | FOS_FILEMUSTEXIST.0 | FOS_FORCEFILESYSTEM.0,
            ));
        }
        if dlg.Show(Some(owner)).is_err() {
            return out;
        }
        let Ok(items) = dlg.GetResults() else { return out };
        for i in 0..items.GetCount().unwrap_or(0) {
            if let Ok(item) = items.GetItemAt(i) {
                if let Ok(p) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                    if let Ok(s) = p.to_string() {
                        out.push(PathBuf::from(s));
                    }
                    CoTaskMemFree(Some(p.0 as *const _));
                }
            }
        }
    }
    out
}

pub(super) fn is_package_file(p: &std::path::Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["apk", "apks", "xapk", "apkm", "zip"].contains(&e.to_ascii_lowercase().as_str()))
}

fn command(id: usize) {
    let hwnd = owner();
    match id {
        ID_INSTALL => {
            let files = pick_files(hwnd);
            if !files.is_empty() {
                super::manager_install(files);
            }
        }
        ID_OPEN => {
            if let Some(r) = selected() {
                super::manager_open(r.package);
            }
        }
        ID_UNINSTALL => {
            if let Some(r) = selected().filter(|r| !r.system) {
                let text = format!(
                    "Uninstall {}?\n\nThe app and its data are removed from Android, and its Start Menu entry is removed.",
                    r.label
                );
                let answer = unsafe {
                    MessageBoxW(
                        Some(hwnd),
                        &HSTRING::from(text),
                        w!("Uninstall Android app"),
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                    )
                };
                if answer == IDYES {
                    super::manager_uninstall(r.package);
                }
            }
        }
        ID_START => {
            if let Some(r) = selected() {
                super::manager_set_start(r.package, !r.in_start);
            }
        }
        ID_REFRESH => super::manager_refresh(),
        _ => {}
    }
}

fn context_menu() {
    let Some(r) = selected() else { return };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, w!("Open"));
        let start = if r.in_start { w!("Remove from Start") } else { w!("Add to Start") };
        let _ = AppendMenuW(menu, MF_STRING, ID_START, start);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let flags = if r.system { MF_STRING | MF_GRAYED } else { MF_STRING };
        let _ = AppendMenuW(menu, flags, ID_UNINSTALL, w!("Uninstall…"));
        let _ = SetMenuDefaultItem(menu, ID_OPEN as u32, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, None, owner(), None);
        let _ = DestroyMenu(menu);
    }
}

/// Keyboard handling for the manager inside the broker's message loop. Returns true if handled.
pub fn pre_translate(msg: &MSG) -> bool {
    let Some(hwnd) = with(|m| m.hwnd) else { return false };
    unsafe {
        if msg.hwnd != hwnd && !IsChild(hwnd, msg.hwnd).as_bool() {
            return false;
        }
        if msg.message == WM_KEYDOWN {
            let vk = msg.wParam.0 as u16;
            if vk == VK_F5.0 {
                command(ID_REFRESH);
                return true;
            }
            if vk == b'O' as u16 && GetKeyState(VK_CONTROL.0 as i32) < 0 {
                command(ID_INSTALL);
                return true;
            }
        }
        IsDialogMessageW(hwnd, msg).as_bool()
    }
}

pub(super) fn dropped_files(hdrop: HDROP) -> Vec<PathBuf> {
    let mut out = Vec::new();
    unsafe {
        let n = DragQueryFileW(hdrop, u32::MAX, None);
        for i in 0..n {
            let len = DragQueryFileW(hdrop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            DragQueryFileW(hdrop, i, Some(&mut buf));
            out.push(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
        DragFinish(hdrop);
    }
    out
}

fn on_dpi_changed(dpi: u32) {
    let Some((list, old_font, old_images, buttons, status, progress)) =
        with(|m| (m.list, m.font, m.images, m.buttons, m.status, m.progress))
    else {
        return;
    };
    let font = message_font(dpi);
    let icon_px = scale(32, dpi);
    let images = new_image_list(icon_px);
    unsafe {
        for h in buttons.iter().chain([&list, &status, &progress]) {
            SendMessageW(*h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        }
        SendMessageW(list, LVM_SETIMAGELIST, Some(WPARAM(LVSIL_SMALL as usize)), Some(LPARAM(images.0 as isize)));
        let _ = DeleteObject(old_font.into());
        let _ = ImageList_Destroy(Some(old_images));
    }
    set_columns(list, dpi);
    let rows = with(|m| {
        m.font = font;
        m.images = images;
        m.icon_px = icon_px;
        m.icons.clear();
        m.dpi = dpi;
        m.rows.clone()
    })
    .unwrap_or_default();
    set_rows(rows, None);
    layout();
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SIZE => {
                layout();
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lp.0 as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96);
                mmi.ptMinTrackSize = POINT { x: scale(640, dpi), y: scale(360, dpi) };
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                on_dpi_changed((wp.0 & 0xffff) as u32);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => {
                SetBkMode(HDC(wp.0 as *mut _), TRANSPARENT);
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
            WM_COMMAND => {
                let id = wp.0 & 0xffff;
                match id {
                    // Enter in the list (dialog navigation sends IDOK).
                    1 => command(ID_OPEN),
                    ID_INSTALL | ID_OPEN | ID_UNINSTALL | ID_START | ID_REFRESH => command(id),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_NOTIFY => {
                let hdr = &*(lp.0 as *const NMHDR);
                if hdr.idFrom == ID_LIST {
                    match hdr.code {
                        NM_DBLCLK => {
                            let act = &*(lp.0 as *const NMITEMACTIVATE);
                            if act.iItem >= 0 {
                                command(ID_OPEN);
                            }
                        }
                        NM_RCLICK => context_menu(),
                        LVN_ITEMCHANGED => update_buttons(),
                        LVN_KEYDOWN => {
                            let kd = &*(lp.0 as *const NMLVKEYDOWN);
                            if kd.wVKey == VK_DELETE.0 {
                                command(ID_UNINSTALL);
                            }
                        }
                        LVN_GETEMPTYMARKUP => {
                            let em = &mut *(lp.0 as *mut NMLVEMPTYMARKUP);
                            em.dwFlags = EMF_CENTERED;
                            let text = "No Android apps yet.\nDrop .apk files here, or click Install APK…";
                            for (i, c) in text.encode_utf16().take(em.szMarkup.len() - 1).enumerate() {
                                em.szMarkup[i] = c;
                            }
                            return LRESULT(1);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_DROPFILES => {
                let files: Vec<PathBuf> = dropped_files(HDROP(wp.0 as *mut _)).into_iter().filter(|p| is_package_file(p)).collect();
                if files.is_empty() {
                    error_box("Droidport", "Drop Android app files (.apk, .apks, .xapk, .apkm) to install them.");
                } else {
                    let _ = SetForegroundWindow(hwnd);
                    super::manager_install(files);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let state = MGR.with(|m| m.borrow_mut().take());
                if let Some(m) = state {
                    let _ = DeleteObject(m.font.into());
                    let _ = ImageList_Destroy(Some(m.images));
                }
                OPEN.store(false, Ordering::Relaxed);
                super::ui_event(super::UiEvent::ManagerClosed);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn package_files() {
        use std::path::Path;
        assert!(super::is_package_file(Path::new(r"C:\x\App.APK")));
        assert!(super::is_package_file(Path::new("bundle.xapk")));
        assert!(!super::is_package_file(Path::new("notes.txt")));
    }
}
