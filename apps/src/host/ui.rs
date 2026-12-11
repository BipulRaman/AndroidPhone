//! UI-thread plumbing: a hidden controller window that runs closures posted from async tasks,
//! and the notification-area icon.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::OnceLock;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

pub const WM_APP_RUN: u32 = WM_APP + 1;
pub const WM_APP_FRAME: u32 = WM_APP + 2;
pub const WM_APP_TRAY: u32 = WM_APP + 3;

const MENU_POWER: usize = 1;
const MENU_QUIT: usize = 2;
const MENU_MANAGE: usize = 3;
const MENU_PHONE: usize = 4;
const MENU_SETTINGS: usize = 5;

/// HWNDs are plain handles; this wrapper lets them cross threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SendHwnd(pub isize);
unsafe impl Send for SendHwnd {}
unsafe impl Sync for SendHwnd {}

impl SendHwnd {
    pub fn get(self) -> HWND {
        HWND(self.0 as *mut _)
    }
    pub fn from(h: HWND) -> Self {
        SendHwnd(h.0 as isize)
    }
}

type Job = Box<dyn FnOnce() + Send>;
static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static CONTROLLER: OnceLock<SendHwnd> = OnceLock::new();
static TRAY_ICON: OnceLock<isize> = OnceLock::new();

/// Runs `f` on the UI thread.
pub fn post(f: impl FnOnce() + Send + 'static) {
    QUEUE.lock().unwrap().push_back(Box::new(f));
    if let Some(h) = CONTROLLER.get() {
        unsafe {
            let _ = PostMessageW(Some(h.get()), WM_APP_RUN, WPARAM(0), LPARAM(0));
        }
    }
}

/// Runs `f` on the UI thread and awaits its result.
pub async fn call<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> anyhow::Result<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    post(move || {
        let _ = tx.send(f());
    });
    Ok(rx.await?)
}

pub fn quit() {
    post(|| unsafe { PostQuitMessage(0) });
}

/// The hidden controller window (it also owns what Droidport puts on Windows' clipboard).
pub fn controller() -> Option<HWND> {
    CONTROLLER.get().map(|h| h.get())
}

/// Modal error message (UI thread).
pub fn error_box(title: &str, text: &str) {
    use windows::core::HSTRING;
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title), MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
    }
}

unsafe extern "system" fn controller_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_RUN => {
            loop {
                let job = QUEUE.lock().unwrap().pop_front();
                match job {
                    Some(j) => j(),
                    None => break,
                }
            }
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let ev = (lp.0 & 0xffff) as u32;
            if ev == WM_LBUTTONUP {
                super::on_tray_phone();
            } else if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                unsafe { show_tray_menu(hwnd) };
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wp.0 & 0xffff {
                MENU_PHONE => super::on_tray_phone(),
                MENU_MANAGE => super::on_tray_manage(),
                MENU_SETTINGS => super::open_settings(),
                MENU_POWER => super::on_tray_power(),
                MENU_QUIT => super::on_tray_quit(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            super::on_session_ending(hwnd);
            LRESULT(1)
        }
        WM_CLIPBOARDUPDATE => {
            if let Some(text) = super::clipboard::on_windows_change() {
                super::ui_event(super::UiEvent::ClipboardToAndroid { text });
            }
            LRESULT(0)
        }
        WM_ENDSESSION => {
            if wp.0 != 0 {
                super::on_session_end(hwnd);
            } else {
                super::on_session_end_cancelled(hwnd);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Dispatches messages on the UI thread until `done` returns true (for work that must finish
/// inside a message handler but needs the UI thread, e.g. saving Android at sign-out).
pub fn pump_until(mut done: impl FnMut() -> bool) {
    unsafe {
        let mut msg = MSG::default();
        while !done() {
            let _ = MsgWaitForMultipleObjectsEx(None, 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    PostQuitMessage(msg.wParam.0 as i32);
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_PHONE, w!("Open Android Phone"));
        let _ = SetMenuDefaultItem(menu, MENU_PHONE as u32, 0);
        let power = if super::android_running() { w!("Turn phone off (save and free memory)") } else { w!("Turn phone on") };
        let _ = AppendMenuW(menu, MF_STRING, MENU_POWER, power);
        let _ = AppendMenuW(menu, MF_STRING, MENU_MANAGE, w!("Manage apps on Windows…"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Phone settings…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit Droidport"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

/// Creates the hidden controller window. Must be called on the UI thread before `post`.
///
/// A hidden top-level window rather than a message-only one: only top-level windows are told
/// when Windows shuts down or signs out, which is when Android must be saved.
pub fn init_controller() -> anyhow::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(controller_proc),
            hInstance: hinst.into(),
            lpszClassName: w!("DroidportController"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("DroidportController"),
            w!("Droidport"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;
        let _ = CONTROLLER.set(SendHwnd::from(hwnd));
        Ok(hwnd)
    }
}

fn tip(text: &str) -> [u16; 128] {
    let mut buf = [0u16; 128];
    for (i, c) in text.encode_utf16().take(127).enumerate() {
        buf[i] = c;
    }
    buf
}

pub fn tray_add(icon: HICON, text: &str) {
    let Some(h) = CONTROLLER.get() else { return };
    let _ = TRAY_ICON.set(icon.0 as isize);
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: h.get(),
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: icon,
        szTip: tip(text),
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

pub fn tray_tip(text: &str) {
    let Some(h) = CONTROLLER.get() else { return };
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: h.get(),
        uID: 1,
        uFlags: NIF_TIP,
        szTip: tip(text),
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

pub fn tray_remove() {
    let Some(h) = CONTROLLER.get() else { return };
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: h.get(),
        uID: 1,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Builds an HICON from straight RGBA pixels.
pub fn icon_from_rgba(img: &image::RgbaImage) -> Option<HICON> {
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    let (w, h) = img.dimensions();
    let bgra: Vec<u8> = img.pixels().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
    unsafe {
        let color = CreateBitmap(w as i32, h as i32, 1, 32, Some(bgra.as_ptr() as *const _));
        let mask_bits = vec![0u8; (w.div_ceil(16) * 2 * h) as usize];
        let mask = CreateBitmap(w as i32, h as i32, 1, 1, Some(mask_bits.as_ptr() as *const _));
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

/// Droidport's own icon (Android-green rounded square with a robot head), drawn at runtime so
/// the binaries need no resource compiler.
pub fn droidport_icon(size: u32) -> image::RgbaImage {
    use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform};
    let mut pm = Pixmap::new(size, size).expect("icon size");
    let s = size as f32;
    let mut paint = Paint { anti_alias: true, ..Default::default() };
    paint.set_color_rgba8(0x3d, 0xdc, 0x84, 255);
    let r = s * 0.22;
    let mut pb = PathBuilder::new();
    pb.move_to(r, 0.0);
    pb.line_to(s - r, 0.0);
    pb.quad_to(s, 0.0, s, r);
    pb.line_to(s, s - r);
    pb.quad_to(s, s, s - r, s);
    pb.line_to(r, s);
    pb.quad_to(0.0, s, 0.0, s - r);
    pb.line_to(0.0, r);
    pb.quad_to(0.0, 0.0, r, 0.0);
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    paint.set_color_rgba8(255, 255, 255, 255);
    // Head: upper half-disc.
    let mut pb = PathBuilder::new();
    let (cx, cy, hr) = (s * 0.5, s * 0.62, s * 0.30);
    pb.move_to(cx - hr, cy);
    pb.cubic_to(cx - hr, cy - hr * 1.33, cx + hr, cy - hr * 1.33, cx + hr, cy);
    pb.close();
    if let Some(p) = pb.finish() {
        pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
    paint.set_color_rgba8(0x3d, 0xdc, 0x84, 255);
    for ex in [cx - hr * 0.45, cx + hr * 0.45] {
        if let Some(p) = PathBuilder::from_circle(ex, cy - hr * 0.42, s * 0.035) {
            pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    crate::apk::icon::to_rgba(&pm)
}
