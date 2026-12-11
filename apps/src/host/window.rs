//! One native Windows window per Android app: D3D11 flip-model presentation of the app's
//! Android display, pointer/keyboard/wheel input mapped to that display, DPI-aware live resize.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow, ScreenToClient,
    ValidateRect,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_F4, VK_F11, VK_SHIFT};
use windows::Win32::UI::Input::Pointer::{
    GetPointerInfo, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT, POINTER_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};

use super::frames::FrameShared;
use super::render::{CompSurface, GdiSurface, Gpu, Presenter};
use super::ui::{SendHwnd, WM_APP_FRAME};
use super::{UiEvent, ui_event};
use crate::apk::Orientation;
use crate::pb::ctl::{
    InputEvent, KeyboardEvent, Touch, TouchEvent, input_event::Type as Ev,
    keyboard_event::{KeyCodeType, KeyEventType},
};
use crate::state::AppEntry;

const RESIZE_TIMER: usize = 1;
const LONG_PRESS: Duration = Duration::from_millis(550);

thread_local! {
    static GPU: RefCell<Option<Gpu>> = const { RefCell::new(None) };
    static CASCADE: RefCell<i32> = const { RefCell::new(0) };
}

fn with_gpu<T>(f: impl FnOnce(&Gpu) -> T) -> Option<T> {
    GPU.with(|g| {
        let mut g = g.borrow_mut();
        if g.is_none() {
            match Gpu::new() {
                Ok(gpu) => {
                    crate::info!(
                        "renderer: DirectComposition surfaces via Direct3D 11 ({}); no overlay planes",
                        if gpu.software { "WARP" } else { "hardware" }
                    );
                    *g = Some(gpu);
                }
                Err(e) => crate::warn!("renderer: {e:#}; using GDI"),
            }
        }
        g.as_ref().map(f)
    })
}

/// Shows an RGBA image stretched over `dest` (client coordinates) or the whole client area,
/// turned `turns` quarter turns counter-clockwise, through a composition surface, or GDI as a
/// fallback. Creates the presenter on first use.
pub(super) fn show_rgba(
    presenter: &mut Option<Presenter>,
    hwnd: HWND,
    rgba: &[u8],
    w: u32,
    h: u32,
    dest: Option<RECT>,
    turns: u8,
) {
    if presenter.is_none() {
        let force_gdi = std::env::var("DROIDPORT_RENDERER").is_ok_and(|v| v.eq_ignore_ascii_case("gdi"));
        *presenter = Some(match (force_gdi, with_gpu(|gpu| CompSurface::new(gpu, hwnd))) {
            (false, Some(Ok(s))) => Presenter::Composition(s),
            (false, Some(Err(e))) => {
                crate::warn!("composition surface: {e:#}; using GDI");
                Presenter::Gdi(GdiSurface::default())
            }
            _ => Presenter::Gdi(GdiSurface::default()),
        });
    }
    if let Some(p) = presenter.as_mut() {
        p.set_dest(dest);
        p.set_turns(turns);
    }
    let failed = match presenter.as_mut() {
        Some(Presenter::Composition(s)) => with_gpu(|gpu| s.present(gpu, hwnd, rgba, w, h))
            .map(|r| r.map_err(|e| crate::warn!("present: {e:#}")).is_err())
            .unwrap_or(true),
        Some(Presenter::Gdi(g)) => {
            g.present(hwnd, rgba, w, h);
            false
        }
        None => true,
    };
    if failed {
        // Device lost or composition unavailable: fall back to GDI for this window.
        let mut g = Presenter::Gdi(GdiSurface::default());
        g.set_dest(dest);
        g.set_turns(turns);
        if let Presenter::Gdi(s) = &mut g {
            s.present(hwnd, rgba, w, h);
        }
        *presenter = Some(g);
    }
}

/// Re-fits the presenter's last image to `dest` (or the client area) after a resize.
pub(super) fn refit(presenter: &mut Option<Presenter>, hwnd: HWND, dest: Option<RECT>) {
    if let Some(p) = presenter.as_mut() {
        p.set_dest(dest);
    }
    match presenter.as_mut() {
        Some(Presenter::Composition(s)) => {
            let _ = with_gpu(|gpu| s.fit(gpu, hwnd));
        }
        Some(Presenter::Gdi(g)) => g.repaint(hwnd),
        None => {}
    }
}

/// Re-fits the presenter's last image to `dest` with `turns` rotation, without clearing to black.
pub(super) fn refit_with_turns(presenter: &mut Option<Presenter>, hwnd: HWND, dest: Option<RECT>, turns: u8) {
    if let Some(p) = presenter.as_mut() {
        p.set_dest(dest);
        p.set_turns(turns);
    }
    match presenter.as_mut() {
        Some(Presenter::Composition(s)) => {
            let _ = with_gpu(|gpu| s.fit(gpu, hwnd));
        }
        Some(Presenter::Gdi(g)) => g.repaint(hwnd),
        None => {}
    }
}

/// Removes the shown image so the window's own painting is visible.
pub(super) fn clear(presenter: &mut Option<Presenter>) {
    match presenter.as_mut() {
        Some(Presenter::Composition(s)) => {
            let _ = with_gpu(|gpu| s.clear(gpu));
        }
        Some(Presenter::Gdi(g)) => g.clear(),
        None => {}
    }
}

struct AppWindow {
    pkg: String,
    frames: Arc<FrameShared>,
    input: UnboundedSender<InputEvent>,
    presenter: Option<Presenter>,
    slot: u32,
    disp: (u32, u32),
    dark: bool,
    splash_icon: Option<image::RgbaImage>,
    /// Blank frames (a display the app hasn't drawn into yet) are not shown before this time;
    /// the splash or the previous good frame stays up instead of flashing black.
    hold_blank_until: Option<Instant>,
    mouse_down: bool,
    right_down: Option<Instant>,
    fullscreen: Option<(WINDOWPLACEMENT, i32)>,
    closing: bool,
    pinch: Arc<super::gesture::Pinch>,
}

impl AppWindow {
    fn send(&self, ev: Ev) {
        let _ = self.input.send(InputEvent { r#type: Some(ev) });
    }

    fn map(&self, hwnd: HWND, pt: POINT) -> (i32, i32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let (cw, ch) = ((rc.right - rc.left).max(1) as i64, (rc.bottom - rc.top).max(1) as i64);
        let (dw, dh) = (self.disp.0.max(1) as i64, self.disp.1.max(1) as i64);
        let x = (pt.x as i64 * dw / cw).clamp(0, dw - 1) as i32;
        let y = (pt.y as i64 * dh / ch).clamp(0, dh - 1) as i32;
        (x, y)
    }

    fn touch(&self, id: i32, x: i32, y: i32, pressure: i32) {
        if self.slot == 0 {
            return;
        }
        self.send(Ev::TouchEvent(TouchEvent {
            touches: vec![Touch { x, y, identifier: id, pressure, touch_major: if pressure > 0 { 8 } else { 0 }, ..Default::default() }],
            display: self.slot as i32,
        }));
    }

    fn key(&self, key: &str) {
        self.send(Ev::KeyEvent(KeyboardEvent { key: key.into(), event_type: KeyEventType::Keypress as i32, ..Default::default() }));
    }

    /// Shows an RGBA image over the client area (composition surface, or GDI as a fallback).
    fn show(&mut self, hwnd: HWND, rgba: &[u8], w: u32, h: u32) {
        show_rgba(&mut self.presenter, hwnd, rgba, w, h, None, 0);
    }

    /// Re-fits the last image to the client area (live resize feedback before Android re-renders).
    fn refit(&mut self, hwnd: HWND) {
        refit(&mut self.presenter, hwnd, None);
    }

    fn present(&mut self, hwnd: HWND) {
        self.frames.pending.store(false, std::sync::atomic::Ordering::Release);
        let Some(frame) = self.frames.take() else { return };
        if self.slot == 0 {
            self.frames.recycle(frame);
            return;
        }
        if let Some(until) = self.hold_blank_until {
            if Instant::now() < until && frame.is_blank() {
                self.frames.recycle(frame);
                return;
            }
            self.hold_blank_until = None;
        }
        self.splash_icon = None;
        self.show(hwnd, &frame.data, frame.w, frame.h);
        self.frames.recycle(frame);
    }

    fn splash(&mut self, hwnd: HWND) {
        let (w, h) = client_size(hwnd);
        let bg = if self.dark { image::Rgba([32, 33, 36, 255]) } else { image::Rgba([243, 243, 243, 255]) };
        let mut img = image::RgbaImage::from_pixel(w, h, bg);
        if let Some(icon) = &self.splash_icon {
            let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
            let s = (96 * dpi / 96).min(w.min(h) / 2).max(16);
            let icon = image::imageops::resize(icon, s, s, image::imageops::FilterType::Triangle);
            image::imageops::overlay(&mut img, &icon, ((w - s) / 2) as i64, ((h - s) / 2) as i64);
        }
        self.show(hwnd, img.as_raw(), w, h);
    }

    fn toggle_fullscreen(&mut self, hwnd: HWND) {
        unsafe {
            if let Some((wp, style)) = self.fullscreen.take() {
                SetWindowLongW(hwnd, GWL_STYLE, style);
                let _ = SetWindowPlacement(hwnd, &wp);
                let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                return;
            }
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let _ = GetWindowPlacement(hwnd, &mut wp);
            let style = GetWindowLongW(hwnd, GWL_STYLE);
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut mi);
            SetWindowLongW(hwnd, GWL_STYLE, (style & !(WS_OVERLAPPEDWINDOW.0 as i32)) | WS_POPUP.0 as i32);
            let r = mi.rcMonitor;
            let _ = SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED);
            self.fullscreen = Some((wp, style));
        }
    }
}

fn this(hwnd: HWND) -> Option<&'static mut AppWindow> {
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppWindow;
    if p.is_null() { None } else { Some(unsafe { &mut *p }) }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lp.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let Some(win) = this(hwnd) else { return DefWindowProcW(hwnd, msg, wp, lp) };
        match msg {
            WM_APP_FRAME => {
                win.present(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                if win.splash_icon.is_some() {
                    win.splash(hwnd);
                } else if let Some(Presenter::Gdi(g)) = win.presenter.as_ref() {
                    g.repaint(hwnd);
                }
                LRESULT(0)
            }
            WM_SIZE => {
                if wp.0 as u32 != SIZE_MINIMIZED {
                    let _ = SetTimer(Some(hwnd), RESIZE_TIMER, 120, None);
                    if win.splash_icon.is_some() {
                        win.splash(hwnd);
                    } else {
                        win.refit(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == RESIZE_TIMER => {
                let _ = KillTimer(Some(hwnd), RESIZE_TIMER);
                let (w, h) = client_size(hwnd);
                ui_event(UiEvent::Resized { pkg: win.pkg.clone(), w, h, dpi: GetDpiForWindow(hwnd) });
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lp.0 as *mut MINMAXINFO);
                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                mmi.ptMinTrackSize = POINT { x: 340 * dpi / 96, y: 340 * dpi / 96 };
                LRESULT(0)
            }
            WM_SIZING => {
                // Android displays are limited to a 21:9 aspect ratio either way.
                let r = &mut *(lp.0 as *mut RECT);
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                let edge = wp.0 as u32;
                if w * 9 > h * 21 {
                    if edge == WMSZ_TOP || edge == WMSZ_BOTTOM { r.right = r.left + h * 21 / 9 } else { r.bottom = r.top + w * 9 / 21 }
                } else if h * 9 > w * 21 {
                    if edge == WMSZ_LEFT || edge == WMSZ_RIGHT { r.bottom = r.top + w * 21 / 9 } else { r.right = r.left + h * 9 / 21 }
                }
                LRESULT(1)
            }
            WM_ACTIVATE => {
                let active = (wp.0 & 0xffff) as u32 != WA_INACTIVE;
                ui_event(UiEvent::Focus { pkg: win.pkg.clone(), active });
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
                let id = (wp.0 & 0xffff) as u32;
                let mut pi = POINTER_INFO::default();
                if GetPointerInfo(id, &mut pi).is_err() {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                let mut pt = pi.ptPixelLocation;
                let _ = ScreenToClient(hwnd, &mut pt);
                let (x, y) = win.map(hwnd, pt);
                const PT_MOUSE: i32 = 4;
                if pi.pointerType.0 == PT_MOUSE {
                    let change = pi.ButtonChangeType.0;
                    match change {
                        1 => {
                            // left down
                            SetCapture(hwnd);
                            win.mouse_down = true;
                            win.touch(0, x, y, 1);
                            ui_event(UiEvent::Touched { pkg: win.pkg.clone() });
                        }
                        2 => {
                            let _ = ReleaseCapture();
                            win.mouse_down = false;
                            win.touch(0, x, y, 0);
                        }
                        3 => {
                            // right down: long-press (context menu), like ChromeOS
                            win.right_down = Some(Instant::now());
                            win.touch(1, x, y, 1);
                        }
                        4 => {
                            let held = win.right_down.take().map(|t| t.elapsed()).unwrap_or(LONG_PRESS);
                            let tx = win.input.clone();
                            let slot = win.slot as i32;
                            let up = InputEvent {
                                r#type: Some(Ev::TouchEvent(TouchEvent {
                                    touches: vec![Touch { x, y, identifier: 1, pressure: 0, ..Default::default() }],
                                    display: slot,
                                })),
                            };
                            if held >= LONG_PRESS {
                                let _ = tx.send(up);
                            } else {
                                super::spawn(async move {
                                    tokio::time::sleep(LONG_PRESS - held).await;
                                    let _ = tx.send(up);
                                });
                            }
                        }
                        7 => win.key("GoBack"),         // XBUTTON1 (mouse back)
                        9 => win.key("BrowserForward"), // XBUTTON2 (mouse forward)
                        _ => {
                            if win.mouse_down && pi.pointerFlags.contains(POINTER_FLAG_FIRSTBUTTON) {
                                win.touch(0, x, y, 1);
                            }
                        }
                    }
                } else {
                    // Touch & pen: real multi-touch. Identifier 2.. keeps clear of mouse slots.
                    let tid = 2 + (pi.pointerId % 8) as i32;
                    if msg == WM_POINTERUP || !pi.pointerFlags.contains(POINTER_FLAG_INCONTACT) {
                        win.touch(tid, x, y, 0);
                    } else {
                        if msg == WM_POINTERDOWN {
                            ui_event(UiEvent::Touched { pkg: win.pkg.clone() });
                        }
                        win.touch(tid, x, y, 1);
                    }
                }
                LRESULT(0)
            }
            WM_POINTERWHEEL | WM_POINTERHWHEEL | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let notches = ((wp.0 >> 16) & 0xffff) as u16 as i16 as f32 / 120.0;
                let mut pt = POINT { x: (lp.0 & 0xffff) as u16 as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let (x, y) = win.map(hwnd, pt);
                let horizontal = msg == WM_POINTERHWHEEL || msg == WM_MOUSEHWHEEL;
                if win.slot != 0 {
                    if super::gesture::held(VK_CONTROL) && !horizontal {
                        let (w, h) = (win.disp.0.max(1) as i32, win.disp.1.max(1) as i32);
                        let map = move |x: f32, y: f32| ((x.round() as i32).clamp(0, w - 1), (y.round() as i32).clamp(0, h - 1));
                        let size = (w as f32, h as f32);
                        win.pinch.wheel(notches, (x as f32, y as f32), size, win.slot as i32, win.input.clone(), map);
                    } else {
                        let (v, h) = super::gesture::wheel_axes(notches, horizontal, super::gesture::held(VK_SHIFT));
                        ui_event(UiEvent::Scroll { pkg: Some(win.pkg.clone()), x, y, v, h });
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
                let vk = wp.0 as u16;
                let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                if (msg == WM_SYSKEYDOWN || msg == WM_SYSKEYUP) && vk == VK_F4.0 {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                if vk == VK_F11.0 {
                    if down && (lp.0 >> 30) & 1 == 0 {
                        win.toggle_fullscreen(hwnd);
                    }
                    return LRESULT(0);
                }
                if vk == VK_ESCAPE.0 {
                    if down {
                        win.key("GoBack");
                    }
                    return LRESULT(0);
                }
                let scan = ((lp.0 >> 16) & 0xff) as i32 | if (lp.0 >> 24) & 1 == 1 { 0xe000 } else { 0 };
                if scan != 0 && win.slot != 0 {
                    win.send(Ev::KeyEvent(KeyboardEvent {
                        code_type: KeyCodeType::Win as i32,
                        event_type: if down { KeyEventType::Keydown } else { KeyEventType::Keyup } as i32,
                        key_code: scan,
                        ..Default::default()
                    }));
                }
                LRESULT(0)
            }
            WM_CHAR | WM_SYSCHAR => LRESULT(0),
            WM_CLOSE => {
                if !win.closing {
                    win.closing = true;
                    ui_event(UiEvent::Closed { pkg: win.pkg.clone() });
                }
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppWindow;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if !p.is_null() {
                    drop(Box::from_raw(p));
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn register_class() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("DroidportApp"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

pub fn system_dark_mode() -> bool {
    windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_u32("AppsUseLightTheme"))
        .map(|v| v == 0)
        .unwrap_or(false)
}

/// Initial client size (dp) for an app, from its preferred orientation.
fn initial_dp(o: Orientation) -> (i32, i32) {
    match o {
        Orientation::Portrait => (400, 780),
        Orientation::Landscape => (1024, 640),
        Orientation::Any => (480, 840),
    }
}

pub struct Created {
    pub hwnd: SendHwnd,
    pub w: u32,
    pub h: u32,
    pub dpi: u32,
}

/// Creates and shows an app window with a splash; frames start once a display is attached.
pub fn create(entry: &AppEntry, frames: Arc<FrameShared>, input: UnboundedSender<InputEvent>, ui_scale: f32) -> Result<Created> {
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
        let (ww, wh) = (work.right - work.left, work.bottom - work.top);
        let scale = dx as f32 / 96.0 * ui_scale;
        let (wdp, hdp) = initial_dp(entry.orientation);
        let (mut cw, mut ch) = ((wdp as f32 * scale) as i32, (hdp as f32 * scale) as i32);
        let fit = (ww as f32 * 0.9 / cw as f32).min(wh as f32 * 0.88 / ch as f32).min(1.0);
        cw = (cw as f32 * fit) as i32;
        ch = (ch as f32 * fit) as i32;
        let style = WS_OVERLAPPEDWINDOW;
        // Keep the GDI redirection surface: it is what the GDI fallback presenter draws into.
        let ex = WS_EX_APPWINDOW;
        let mut rc = RECT { left: 0, top: 0, right: cw, bottom: ch };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, ex, dx);
        let (fw, fh) = (rc.right - rc.left, rc.bottom - rc.top);
        let step = CASCADE.with(|c| {
            let mut c = c.borrow_mut();
            *c = (*c + 1) % 8;
            *c
        }) * 28 * dx as i32 / 96;
        let x = work.left + (ww - fw) / 2 + step - 3 * 28;
        let y = work.top + ((wh - fh) / 2 + step - 3 * 28).max(0);

        let splash_icon = entry
            .icon
            .as_ref()
            .and_then(|p| image::open(p.with_extension("png")).ok())
            .map(|i| i.to_rgba8());
        let dark = system_dark_mode();
        let state = Box::new(AppWindow {
            pkg: entry.package.clone(),
            frames: frames.clone(),
            input,
            presenter: None,
            slot: 0,
            disp: (cw as u32, ch as u32),
            dark,
            splash_icon,
            hold_blank_until: Some(Instant::now() + Duration::from_secs(4)),
            mouse_down: false,
            right_down: None,
            fullscreen: None,
            closing: false,
            pinch: Arc::default(),
        });
        let hinst = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            ex,
            w!("DroidportApp"),
            &HSTRING::from(entry.label.as_str()),
            style,
            x,
            y,
            fw,
            fh,
            None,
            None,
            Some(hinst.into()),
            Some(Box::into_raw(state) as *const _),
        )?;
        frames.set_hwnd(SendHwnd::from(hwnd));
        if let Err(e) = crate::shell::set_window_identity(hwnd, entry) {
            crate::warn!("window identity: {e:#}");
        }
        if let Some(ico) = &entry.icon {
            let p = HSTRING::from(ico.as_os_str());
            for (kind, size) in [(ICON_BIG, 32), (ICON_SMALL, 16)] {
                let s = size * dx as i32 / 96;
                if let Ok(h) = LoadImageW(None, &p, IMAGE_ICON, s, s, LR_LOADFROMFILE) {
                    SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(h.0 as isize)));
                }
            }
        }
        let flag: i32 = dark as i32;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &flag as *const _ as *const _, 4);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        if let Some(win) = this(hwnd) {
            win.splash(hwnd);
        }
        let (w, h) = client_size(hwnd);
        Ok(Created { hwnd: SendHwnd::from(hwnd), w, h, dpi: GetDpiForWindow(hwnd) })
    }
}

/// Attaches (or re-attaches) an emulator display slot of `w`x`h` to the window.
pub fn set_display(hwnd: SendHwnd, slot: u32, w: u32, h: u32) {
    if let Some(win) = this(hwnd.get()) {
        if slot != 0 && (slot != win.slot || (w, h) != win.disp) {
            // A fresh or resized display can produce a black frame before the app redraws;
            // keep the current image up instead of flashing black.
            win.hold_blank_until = Some(Instant::now() + Duration::from_millis(1500));
        }
        win.slot = slot;
        win.disp = (w, h);
    }
}

/// Updates title and taskbar/window icons once the app's real label and icon are known.
pub fn set_identity(hwnd: SendHwnd, entry: &AppEntry) {
    unsafe {
        let h = hwnd.get();
        let _ = SetWindowTextW(h, &HSTRING::from(entry.label.as_str()));
        let _ = crate::shell::set_window_identity(h, entry);
        if let Some(ico) = &entry.icon {
            let dpi = GetDpiForWindow(h).max(96) as i32;
            let p = HSTRING::from(ico.as_os_str());
            for (kind, size) in [(ICON_BIG, 32), (ICON_SMALL, 16)] {
                let s = size * dpi / 96;
                if let Ok(icon) = LoadImageW(None, &p, IMAGE_ICON, s, s, LR_LOADFROMFILE) {
                    SendMessageW(h, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
                }
            }
        }
    }
}

pub fn set_title(hwnd: SendHwnd, title: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd.get(), &HSTRING::from(title));
    }
}

pub fn focus(hwnd: SendHwnd) {
    unsafe {
        let h = hwnd.get();
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = SetForegroundWindow(h);
    }
}

/// Closes without reporting back (the broker already knows).
pub fn destroy(hwnd: SendHwnd) {
    if let Some(win) = this(hwnd.get()) {
        win.closing = true;
    }
    unsafe {
        let _ = DestroyWindow(hwnd.get());
    }
}

pub fn client(hwnd: SendHwnd) -> (u32, u32, u32) {
    let (w, h) = client_size(hwnd.get());
    (w, h, unsafe { GetDpiForWindow(hwnd.get()) })
}
