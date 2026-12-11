//! "Phone settings": the Android phone's memory, processors and storage.
//!
//! Memory and processor changes restart the phone with a full boot and keep everything on it. A
//! new storage size resets the phone (Android encrypts its storage, so it can't be resized in
//! place); the broker then reinstalls the apps that were installed from files on this PC.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_WINDOW, DeleteObject, GetMonitorInfoW, GetSysColorBrush, HDC, HFONT, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};

use super::{UiEvent, ui_event};
use crate::plan::{ConfigChoices, VmProfile};

/// What the dialog shows; gathered by the broker.
pub struct Info {
    pub current: VmProfile,
    pub choices: ConfigChoices,
    pub host_ram_mb: u64,
    pub host_cpus: u32,
    pub free_disk_gb: f64,
    /// Space used on Android's storage (known while the phone is on).
    pub used_mb: Option<u64>,
    /// Android may use the PC's webcam and microphone.
    pub camera_mic: bool,
    /// The clipboard is shared with Windows.
    pub clipboard: bool,
}

const ID_APPLY: usize = 1; // IDOK: Enter
const ID_CANCEL: usize = 2; // IDCANCEL: Esc
const ID_MEMORY: usize = 201;
const ID_CORES: usize = 202;
const ID_STORAGE: usize = 203;
const ID_CAMERA: usize = 204;
const ID_CLIPBOARD: usize = 205;
const ID_HINT: usize = 300;

struct Dlg {
    hwnd: HWND,
    font: HFONT,
    current: VmProfile,
    combos: [(HWND, Vec<u32>); 3],
    camera: HWND,
    camera_mic: bool,
    clipboard: HWND,
    share_clipboard: bool,
}

thread_local! {
    static DLG: RefCell<Option<Dlg>> = const { RefCell::new(None) };
}

fn gb(mb: u32) -> String {
    if mb % 1024 == 0 { format!("{} GB", mb / 1024) } else { format!("{:.1} GB", mb as f64 / 1024.0) }
}

/// Keyboard navigation (Tab, Enter, Esc) for the dialog; call from the message loop.
pub fn pre_translate(msg: &MSG) -> bool {
    let Some(hwnd) = DLG.with(|d| d.borrow().as_ref().map(|d| d.hwnd)) else { return false };
    unsafe { IsDialogMessageW(hwnd, msg).as_bool() }
}

/// Opens the dialog (or brings it forward). UI thread.
pub fn show(info: Info) {
    if let Some(h) = DLG.with(|d| d.borrow().as_ref().map(|d| d.hwnd)) {
        unsafe {
            let _ = SetForegroundWindow(h);
        }
        return;
    }
    super::manager::enable_visual_styles();
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: w!("DroidportSettings"),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let (mut dpi, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let px = |v: i32| v * dpi as i32 / 96;
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
        let ex = WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT;
        let mut rc = RECT { left: 0, top: 0, right: px(460), bottom: px(414) };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, ex, dpi);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;
        let (x, y) = (work.left + (work.right - work.left - w) / 2, work.top + (work.bottom - work.top - h) / 2);
        let Ok(hwnd) = CreateWindowExW(ex, w!("DroidportSettings"), w!("Phone settings"), style, x, y, w, h, None, None, Some(hinst.into()), None)
        else {
            return;
        };
        let font = super::manager::message_font(dpi);
        let child = |class: windows::core::PCWSTR, text: &str, style: u32, id: usize, x: i32, y: i32, w: i32, h: i32| -> HWND {
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(text),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
                px(x),
                px(y),
                px(w),
                px(h),
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(hinst.into()),
                None,
            )
            .unwrap_or_default();
            SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            c
        };
        let cur = &info.current;
        let used = match info.used_mb {
            Some(mb) => format!("{} used · ", gb(mb as u32)),
            None => String::new(),
        };
        let rows = [
            (
                "Memory (RAM)",
                ID_MEMORY,
                info.choices.memory_mb.iter().map(|m| gb(*m)).collect::<Vec<_>>(),
                info.choices.memory_mb.clone(),
                cur.memory_mb,
                format!("This PC has {}. The saved phone state takes as much disk space as its memory.", gb(info.host_ram_mb as u32)),
            ),
            (
                "Processors",
                ID_CORES,
                info.choices.cores.iter().map(|c| c.to_string()).collect(),
                info.choices.cores.clone(),
                cur.cores,
                format!("This PC has {} logical processors.", info.host_cpus),
            ),
            (
                "Storage",
                ID_STORAGE,
                info.choices.data_gb.iter().map(|g| format!("{g} GB")).collect(),
                info.choices.data_gb.clone(),
                cur.data_gb,
                format!("{used}{:.0} GB free on this PC's drive. Disk space is used only as the phone fills up.", info.free_disk_gb),
            ),
        ];
        let mut combos: Vec<(HWND, Vec<u32>)> = Vec::new();
        for (i, (label, id, items, values, current, hint)) in rows.into_iter().enumerate() {
            let top = 20 + i as i32 * 72;
            child(w!("STATIC"), label, 0, 0, 20, top + 4, 150, 22);
            let combo = child(w!("COMBOBOX"), "", (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0 | WS_VSCROLL.0, id, 190, top, 250, 240);
            for it in &items {
                SendMessageW(combo, CB_ADDSTRING, None, Some(LPARAM(HSTRING::from(it.as_str()).as_ptr() as isize)));
            }
            let sel = values.iter().position(|v| *v == current).unwrap_or(0);
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(sel)), None);
            child(w!("STATIC"), &hint, 0, ID_HINT + i, 190, top + 32, 250, 36);
            combos.push((combo, values));
        }
        let camera = child(
            w!("BUTTON"),
            "Let Android use this PC's camera and microphone (only when an app asks)",
            (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
            ID_CAMERA,
            20,
            234,
            420,
            24,
        );
        if info.camera_mic {
            SendMessageW(camera, BM_SETCHECK, Some(WPARAM(1)), None);
        }
        let clipboard = child(
            w!("BUTTON"),
            "Share the clipboard with Windows (copy on one, paste on the other)",
            (BS_AUTOCHECKBOX as u32) | WS_TABSTOP.0,
            ID_CLIPBOARD,
            20,
            262,
            420,
            24,
        );
        if info.clipboard {
            SendMessageW(clipboard, BM_SETCHECK, Some(WPARAM(1)), None);
        }
        child(
            w!("STATIC"),
            "Memory, processor and camera changes restart the phone with a full boot (about a \
             minute). A new storage size resets the phone: apps installed from files on this PC \
             are installed again, everything else on it is erased.",
            0,
            ID_HINT + 3,
            20,
            298,
            420,
            54,
        );
        child(w!("BUTTON"), "Apply", (BS_DEFPUSHBUTTON as u32) | WS_TABSTOP.0, ID_APPLY, 240, 368, 96, 30);
        child(w!("BUTTON"), "Cancel", (BS_PUSHBUTTON as u32) | WS_TABSTOP.0, ID_CANCEL, 344, 368, 96, 30);
        let mut it = combos.into_iter();
        let combos = [it.next().unwrap_or_default(), it.next().unwrap_or_default(), it.next().unwrap_or_default()];
        if let Some((first, _)) = combos.first() {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(*first));
        }
        DLG.with(|d| {
            *d.borrow_mut() = Some(Dlg {
                hwnd,
                font,
                current: info.current,
                combos,
                camera,
                camera_mic: info.camera_mic,
                clipboard,
                share_clipboard: info.clipboard,
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn selected(combo: HWND, values: &[u32]) -> Option<u32> {
    let i = unsafe { SendMessageW(combo, CB_GETCURSEL, None, None) }.0;
    usize::try_from(i).ok().and_then(|i| values.get(i).copied())
}

fn apply(hwnd: HWND) {
    let Some((cur, picked, cam_was, cam_now, clip_was, clip_now)) = DLG.with(|d| {
        d.borrow().as_ref().map(|d| {
            let v: Vec<Option<u32>> = d.combos.iter().map(|(c, vals)| selected(*c, vals)).collect();
            let checked = |h: HWND| unsafe { SendMessageW(h, BM_GETCHECK, None, None) }.0 == 1;
            (d.current.clone(), v, d.camera_mic, checked(d.camera), d.share_clipboard, checked(d.clipboard))
        })
    }) else {
        return;
    };
    if clip_now != clip_was {
        ui_event(UiEvent::ShareClipboard { on: clip_now });
    }
    let memory_mb = picked[0].unwrap_or(cur.memory_mb);
    let cores = picked[1].unwrap_or(cur.cores);
    let data_gb = picked[2].unwrap_or(cur.data_gb);
    if (memory_mb, cores, data_gb, cam_now) != (cur.memory_mb, cur.cores, cur.data_gb, cam_was) {
        if data_gb != cur.data_gb {
            let text = format!(
                "Change the phone's storage from {} GB to {data_gb} GB?\n\nThis resets the phone: everything on it is erased, \
                 including accounts, photos, settings and app data. Apps installed from files on this PC are installed again \
                 automatically; apps from Google Play or other stores must be installed again.",
                cur.data_gb
            );
            let answer = unsafe {
                MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("Reset the phone?"), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2)
            };
            if answer != IDYES {
                return;
            }
        }
        ui_event(UiEvent::ApplySettings { memory_mb, cores, data_gb, camera_mic: cam_now });
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                match wp.0 & 0xffff {
                    ID_APPLY => apply(hwnd),
                    ID_CANCEL => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wp.0 as *mut _);
                SetBkMode(dc, TRANSPARENT);
                let id = GetDlgCtrlID(HWND(lp.0 as *mut _)) as usize;
                if id >= ID_HINT {
                    SetTextColor(dc, windows::Win32::Foundation::COLORREF(0x0060_6060));
                }
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                if let Some(d) = DLG.with(|d| d.borrow_mut().take()) {
                    let _ = DeleteObject(d.font.into());
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
