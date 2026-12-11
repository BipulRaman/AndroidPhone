//! The Android phone: Android's own main screen (display 0, with its launcher, status bar,
//! notifications, Play Store and Settings) in one window, with a power button.
//!
//! "On" resumes Android from its saved state in a few seconds; "off" saves it and frees its
//! memory. Apps opened on the phone stay on the phone; apps opened from the Start Menu get their
//! own windows. The screen is letterboxed into the window: GDI paints the bezel, the button bar
//! and the "off" screen, and the presenter shows Android's frames over the screen area.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateFontIndirectW, CreateSolidBrush, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetMonitorInfoW, GetStockObject,
    GetTextFaceW, HDC, HFONT, InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow, NULL_PEN, PAINTSTRUCT, RoundRect, SRCCOPY, ScreenToClient, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    TOOLTIPS_CLASSW, TTM_ADDTOOLW, TTM_NEWTOOLRECTW, TTM_POP, TTM_RELAYEVENT, TTS_ALWAYSTIP, TTS_NOPREFIX,
    TTTOOLINFOW,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_CONTROL, VK_ESCAPE, VK_F4, VK_SHIFT};
use windows::Win32::UI::Input::Pointer::{
    GetPointerInfo, POINTER_FLAG_FIRSTBUTTON, POINTER_FLAG_INCONTACT, POINTER_INFO,
};
use windows::Win32::UI::Shell::HDROP;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use super::frames::{Frame, FrameShared};
use super::gesture::{held, wheel_axes};
use super::render::Presenter;
use super::ui::{SendHwnd, WM_APP_FRAME};
use super::window::{clear, refit_with_turns, show_rgba};
use super::{UiEvent, ui_event};
use crate::pb::ctl::{
    InputEvent, KeyboardEvent, Touch, TouchEvent, input_event::Type as Ev,
    keyboard_event::{KeyCodeType, KeyEventType},
};

/// Android key codes for the phone's buttons.
pub const KEY_HOME: i32 = 3;
pub const KEY_BACK: i32 = 4;
pub const KEY_RECENTS: i32 = 187;
/// The mouse's forward button (browsers go forward).
pub const KEY_FORWARD: i32 = 125;

/// Re-checks Android's density after the window settles at a new size.
const ZOOM_TIMER: usize = 1;

const LONG_PRESS: Duration = Duration::from_millis(550);
/// Android's main display before its first frame arrives (the AVD's screen size).
const DEFAULT_SCREEN: (u32, u32) = (1080, 1920);

#[derive(Clone, Debug, PartialEq)]
pub enum Power {
    Off,
    /// Turning on; the text (boot progress) is shown on the screen.
    Starting(String),
    On,
    /// Saving Android and turning off.
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Btn {
    Power,
    Rotate,
    Back,
    Home,
    Recents,
    Apps,
    Settings,
    More,
}

impl Btn {
    /// Segoe Fluent Icons / Segoe MDL2 Assets code points.
    fn glyph(self) -> u16 {
        match self {
            Btn::Power => 0xE7E8,
            Btn::Rotate => 0xE7AD,
            Btn::Back => 0xE72B,
            Btn::Home => 0xE80F,
            Btn::Recents => 0xE7C4,
            Btn::Apps => 0xE71D,
            Btn::Settings => 0xE713,
            Btn::More => 0xE712,
        }
    }

    /// Needs Android running (the others work on a phone that is off).
    fn needs_power(self) -> bool {
        !matches!(self, Btn::Power | Btn::More)
    }

    fn tip(self) -> PCWSTR {
        match self {
            Btn::Power => w!("Turn the phone on or off"),
            Btn::Rotate => w!("Rotate (portrait / landscape)"),
            Btn::Back => w!("Back (Esc)"),
            Btn::Home => w!("Home"),
            Btn::Recents => w!("Recent apps"),
            Btn::Apps => w!("All apps"),
            Btn::Settings => w!("Android settings"),
            Btn::More => w!("More: install apps, phone settings, manage apps"),
        }
    }
}

/// Tooltips for the bar's buttons. Mouse input arrives as pointer messages, so mouse moves are
/// relayed to the tooltip control rather than letting it subclass the window.
fn create_tips(hwnd: HWND, lay: &Layout) -> HWND {
    super::manager::enable_visual_styles();
    unsafe {
        let Ok(tip) = CreateWindowExW(
            WS_EX_TOPMOST,
            TOOLTIPS_CLASSW,
            PCWSTR::null(),
            WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            Some(hwnd),
            None,
            GetModuleHandleW(None).ok().map(|h| h.into()),
            None,
        ) else {
            return HWND::default();
        };
        for (i, (b, r)) in lay.buttons.iter().enumerate() {
            let ti = TTTOOLINFOW {
                cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
                hwnd,
                uId: i,
                rect: *r,
                lpszText: PWSTR(b.tip().0 as *mut u16),
                ..Default::default()
            };
            SendMessageW(tip, TTM_ADDTOOLW, None, Some(LPARAM(&ti as *const _ as isize)));
        }
        tip
    }
}

/// Keeps the tooltips over the buttons after the bar is laid out again.
fn move_tips(tip: HWND, hwnd: HWND, lay: &Layout) {
    if tip.is_invalid() {
        return;
    }
    for (i, (_, r)) in lay.buttons.iter().enumerate() {
        let ti = TTTOOLINFOW { cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32, hwnd, uId: i, rect: *r, ..Default::default() };
        unsafe {
            SendMessageW(tip, TTM_NEWTOOLRECTW, None, Some(LPARAM(&ti as *const _ as isize)));
        }
    }
}

/// Hands a mouse message (client coordinates) to the tooltip control.
fn relay_tip(tip: HWND, hwnd: HWND, message: u32, pt: POINT) {
    if tip.is_invalid() {
        return;
    }
    let lp = ((pt.y as u16 as u32) << 16 | pt.x as u16 as u32) as isize;
    let mut screen = pt;
    unsafe {
        let _ = ClientToScreen(hwnd, &mut screen);
        let msg = MSG { hwnd, message, wParam: WPARAM(0), lParam: LPARAM(lp), time: GetMessageTime() as u32, pt: screen };
        SendMessageW(tip, TTM_RELAYEVENT, None, Some(LPARAM(&msg as *const _ as isize)));
    }
}

struct Metrics {
    bar: i32,
    pad: i32,
    btn_w: i32,
    btn_h: i32,
    margin: i32,
}

fn metrics(dpi: u32) -> Metrics {
    let s = dpi.max(96) as f32 / 96.0;
    let px = |v: f32| (v * s).round() as i32;
    Metrics { bar: px(48.0), pad: px(10.0), btn_w: px(48.0), btn_h: px(38.0), margin: px(8.0) }
}

struct Layout {
    screen: RECT,
    buttons: [(Btn, RECT); 8],
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
}

fn dpi_of(hwnd: HWND) -> u32 {
    unsafe { GetDpiForWindow(hwnd) }.max(96)
}

/// Screen area (Android's display as shown, aspect-fit) above a bar: power and rotate on the
/// left; back, home and recents in the middle; all apps, settings and more on the right.
fn layout(hwnd: HWND, shown: (u32, u32)) -> Layout {
    let (cw, ch) = client_size(hwnd);
    let m = metrics(dpi_of(hwnd));
    // Narrow windows get narrower buttons rather than overlapping ones.
    let bw = m.btn_w.min((cw - 2 * m.margin) / 9).max(1);
    let top = ch - m.bar + (m.bar - m.btn_h) / 2;
    let at = |left: i32| RECT { left, top, right: left + bw, bottom: top + m.btn_h };
    let center = cw / 2;
    let right = cw - m.margin;
    Layout {
        screen: fit_screen(cw, ch, &m, shown),
        buttons: [
            (Btn::Power, at(m.margin)),
            (Btn::Rotate, at(m.margin + bw)),
            (Btn::Back, at(center - bw * 3 / 2)),
            (Btn::Home, at(center - bw / 2)),
            (Btn::Recents, at(center + bw / 2)),
            (Btn::Apps, at(right - 3 * bw)),
            (Btn::Settings, at(right - 2 * bw)),
            (Btn::More, at(right - bw)),
        ],
    }
}

/// The largest rectangle with the display's aspect ratio that fits above the bar, centered.
fn fit_screen(cw: i32, ch: i32, m: &Metrics, disp: (u32, u32)) -> RECT {
    let (aw, ah) = ((cw - 2 * m.pad).max(1), (ch - m.bar - 2 * m.pad).max(1));
    let (fw, fh) = (disp.0.max(1) as f32, disp.1.max(1) as f32);
    let k = (aw as f32 / fw).min(ah as f32 / fh);
    let (sw, sh) = ((fw * k).round() as i32, (fh * k).round() as i32);
    let (x, y) = ((cw - sw) / 2, m.pad + (ah - sh) / 2);
    RECT { left: x, top: y, right: x + sw, bottom: y + sh }
}

/// Client point -> pixel of the screen as shown, clamped to the screen (drags may leave it).
fn to_display(screen: RECT, disp: (u32, u32), pt: POINT) -> (i32, i32) {
    let (rw, rh) = ((screen.right - screen.left).max(1) as i64, (screen.bottom - screen.top).max(1) as i64);
    let (dw, dh) = (disp.0.max(1) as i64, disp.1.max(1) as i64);
    let x = ((pt.x - screen.left) as i64 * dw / rw).clamp(0, dw - 1) as i32;
    let y = ((pt.y - screen.top) as i64 * dh / rh).clamp(0, dh - 1) as i32;
    (x, y)
}

/// Size of Android's `native` display as shown after `turns` counter-clockwise quarter turns.
fn shown_size(native: (u32, u32), turns: u8) -> (u32, u32) {
    if turns % 2 == 1 { (native.1, native.0) } else { native }
}

/// Pixel (u, v) of the screen as shown -> pixel of Android's display in its native orientation
/// (touch input is in native coordinates; Android applies its own rotation).
fn to_native((u, v): (i32, i32), native: (u32, u32), turns: u8) -> (i32, i32) {
    let (w, h) = (native.0 as i32, native.1 as i32);
    match turns % 4 {
        1 => (w - 1 - v, u),
        2 => (w - 1 - u, h - 1 - v),
        3 => (v, h - 1 - u),
        _ => (u, v),
    }
}

fn inside(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

const BEZEL: COLORREF = rgb(18, 18, 18);
const SCREEN_OFF: COLORREF = rgb(0, 0, 0);
const GLYPH: COLORREF = rgb(228, 228, 228);
const GLYPH_DIM: COLORREF = rgb(110, 110, 110);
const POWER_ON: COLORREF = rgb(110, 214, 140);
const HOVER: COLORREF = rgb(48, 48, 48);
const PRESSED: COLORREF = rgb(68, 68, 68);
const TEXT: COLORREF = rgb(225, 225, 225);
const TEXT_DIM: COLORREF = rgb(150, 150, 150);

struct Phone {
    frames: Arc<FrameShared>,
    input: UnboundedSender<InputEvent>,
    presenter: Option<Presenter>,
    /// Android's display in its native orientation (frames always arrive this way).
    disp: (u32, u32),
    /// Android's display rotation (Surface.ROTATION_*): the frame is shown turned this many
    /// quarter turns counter-clockwise.
    turns: u8,
    power: Power,
    has_frame: bool,
    /// Shown in the title instead of the power state (e.g. install progress).
    status: Option<String>,
    hover: Option<Btn>,
    pressed: Option<Btn>,
    mouse_down: bool,
    right_down: Option<Instant>,
    closing: bool,
    /// Tooltip control for the bar's buttons.
    tip: HWND,
    /// Inside a move/resize drag: Android's density waits for the drop.
    in_size_move: bool,
    /// Rotation request in flight: holds the current aligned frame until Android finishes rotating.
    rotating: bool,
    /// Suppresses zoom timer / intermediate refit during programmatic window reshaping.
    suppress_zoom: bool,
    pinch: Arc<super::gesture::Pinch>,
}

impl Phone {
    fn send(&self, ev: Ev) {
        let _ = self.input.send(InputEvent { r#type: Some(ev) });
    }

    /// The screen as shown (rotated).
    fn shown(&self) -> (u32, u32) {
        shown_size(self.disp, self.turns)
    }

    fn layout(&self, hwnd: HWND) -> Layout {
        layout(hwnd, self.shown())
    }

    /// Client point -> Android display pixel in native orientation (clamped to the screen).
    fn map(&self, lay: &Layout, pt: POINT) -> (i32, i32) {
        to_native(to_display(lay.screen, self.shown(), pt), self.disp, self.turns)
    }

    /// How many times larger than its default size (on this monitor) the screen is shown.
    fn zoom(&self, hwnd: HWND) -> f32 {
        let s = self.layout(hwnd).screen;
        let long = (s.right - s.left).max(s.bottom - s.top) as f32;
        let (work, _) = work_area(hwnd);
        let (dw, dh) = default_screen(self.shown(), work, frame_extra(hwnd), &metrics(dpi_of(hwnd)));
        long / dw.max(dh).max(1) as f32
    }

    /// Android's density follows the window once it settles (not during a drag or rotation).
    fn schedule_zoom(&self, hwnd: HWND, delay_ms: u32) {
        if self.power == Power::On && !self.rotating {
            unsafe {
                SetTimer(Some(hwnd), ZOOM_TIMER, delay_ms, None);
            }
        }
    }

    fn present_frame(&mut self, hwnd: HWND, frame: &Frame) {
        if (frame.w, frame.h) != self.disp {
            crate::info!("phone: frames now {}x{} (were {}x{})", frame.w, frame.h, self.disp.0, self.disp.1);
            self.disp = (frame.w, frame.h);
            invalidate(hwnd);
        }
        let lay = self.layout(hwnd);
        show_rgba(&mut self.presenter, hwnd, &frame.data, frame.w, frame.h, Some(lay.screen), self.turns);
        if !self.has_frame {
            self.has_frame = true;
            invalidate(hwnd);
        }
    }

    fn touch(&self, id: i32, x: i32, y: i32, pressure: i32) {
        if self.power != Power::On {
            return;
        }
        self.send(Ev::TouchEvent(TouchEvent {
            touches: vec![Touch { x, y, identifier: id, pressure, touch_major: if pressure > 0 { 8 } else { 0 }, ..Default::default() }],
            display: 0,
        }));
    }

    fn key(&self, code: i32) {
        if self.power == Power::On {
            ui_event(UiEvent::PhoneKey { code });
        }
    }

    fn click(&mut self, hwnd: HWND, b: Btn, lay: &Layout) {
        if b.needs_power() && self.power != Power::On {
            return;
        }
        match b {
            Btn::Power => match self.power {
                Power::On => ui_event(UiEvent::PhonePower { on: false }),
                Power::Off => ui_event(UiEvent::PhonePower { on: true }),
                _ => {}
            },
            Btn::Rotate => {
                if self.rotating {
                    return;
                }
                let turns = if self.turns % 2 == 0 { 1 } else { 0 };
                // Hold the current aligned frame until Android commits the new rotation, then
                // reshape and present the rotated frame atomically (no sideways flash or black gap).
                self.rotating = true;
                unsafe {
                    let _ = KillTimer(Some(hwnd), ZOOM_TIMER);
                }
                invalidate(hwnd);
                ui_event(UiEvent::PhoneRotate { turns });
            }
            Btn::Back => self.key(KEY_BACK),
            Btn::Home => self.key(KEY_HOME),
            Btn::Recents => self.key(KEY_RECENTS),
            Btn::Apps => {
                let (w, h) = self.shown();
                ui_event(UiEvent::PhoneAllApps { w, h });
            }
            Btn::Settings => ui_event(UiEvent::PhoneSettings),
            Btn::More => self.more_menu(hwnd, lay),
        }
    }

    fn more_menu(&mut self, hwnd: HWND, lay: &Layout) {
        const INSTALL: usize = 1;
        const MANAGE: usize = 2;
        const POWER: usize = 3;
        const SETTINGS: usize = 4;
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(menu, MF_STRING, INSTALL, w!("Install Android app…"));
            let _ = AppendMenuW(menu, MF_STRING, MANAGE, w!("Manage apps on Windows…"));
            let _ = AppendMenuW(menu, MF_STRING, SETTINGS, w!("Phone settings (memory, storage, camera)…"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let (label, flags) = match self.power {
                Power::On => (w!("Turn phone off"), MF_STRING),
                Power::Off => (w!("Turn phone on"), MF_STRING),
                _ => (w!("Turn phone off"), MF_STRING | MF_GRAYED),
            };
            let _ = AppendMenuW(menu, flags, POWER, label);
            let r = lay.buttons.iter().find(|(b, _)| *b == Btn::More).map(|(_, r)| *r).unwrap_or_default();
            let mut pt = POINT { x: r.right, y: r.top };
            let _ = ClientToScreen(hwnd, &mut pt);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
            let _ = DestroyMenu(menu);
            match cmd.0 as usize {
                INSTALL => {
                    let files = super::manager::pick_files(hwnd);
                    if !files.is_empty() {
                        ui_event(UiEvent::PhoneInstall { files });
                    }
                }
                MANAGE => super::open_manager(),
                SETTINGS => super::open_settings(),
                POWER => self.click(hwnd, Btn::Power, lay),
                _ => {}
            }
        }
    }

    fn set_hover(&mut self, hwnd: HWND, b: Option<Btn>) {
        if self.hover != b {
            self.hover = b;
            invalidate(hwnd);
        }
    }

    fn update_title(&self, hwnd: HWND) {
        let state = match &self.power {
            Power::Off => Some("off"),
            Power::Starting(_) => Some("turning on…"),
            Power::Stopping => Some("turning off…"),
            Power::On => None,
        };
        let title = match (&self.status, state) {
            (Some(s), _) => format!("Android Phone — {s}"),
            (None, Some(s)) => format!("Android Phone — {s}"),
            (None, None) => "Android Phone".to_string(),
        };
        unsafe {
            let _ = SetWindowTextW(hwnd, &HSTRING::from(title));
        }
    }
}

fn invalidate(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn make_font(face: &str, px: i32, weight: u32) -> HFONT {
    let mut lf = LOGFONTW { lfHeight: -px, lfWeight: weight as i32, lfQuality: CLEARTYPE_QUALITY, ..Default::default() };
    for (i, c) in face.encode_utf16().take(31).enumerate() {
        lf.lfFaceName[i] = c;
    }
    unsafe { CreateFontIndirectW(&lf) }
}

/// Segoe Fluent Icons (Windows 11) or Segoe MDL2 Assets (Windows 10); both share code points.
fn icon_font(dc: HDC, px: i32) -> HFONT {
    for face in ["Segoe Fluent Icons", "Segoe MDL2 Assets"] {
        let f = make_font(face, px, FW_NORMAL.0);
        unsafe {
            let old = SelectObject(dc, f.into());
            let mut buf = [0u16; 64];
            let n = GetTextFaceW(dc, Some(&mut buf)).max(0) as usize;
            SelectObject(dc, old);
            let got = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
            if got.trim_end_matches('\0').eq_ignore_ascii_case(face) {
                return f;
            }
            let _ = DeleteObject(f.into());
        }
    }
    make_font("Segoe UI Symbol", px, FW_NORMAL.0)
}

fn fill(dc: HDC, r: &RECT, c: COLORREF) {
    unsafe {
        let b = CreateSolidBrush(c);
        FillRect(dc, r, b);
        let _ = DeleteObject(b.into());
    }
}

fn round_fill(dc: HDC, r: &RECT, c: COLORREF, radius: i32) {
    unsafe {
        let b = CreateSolidBrush(c);
        let ob = SelectObject(dc, b.into());
        let op = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = RoundRect(dc, r.left, r.top, r.right + 1, r.bottom + 1, radius, radius);
        SelectObject(dc, op);
        SelectObject(dc, ob);
        let _ = DeleteObject(b.into());
    }
}

fn text(dc: HDC, s: &str, r: RECT, font: HFONT, color: COLORREF) {
    unsafe {
        let old = SelectObject(dc, font.into());
        SetTextColor(dc, color);
        let mut buf: Vec<u16> = s.encode_utf16().collect();
        let mut rc = r;
        DrawTextW(dc, &mut buf, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
        SelectObject(dc, old);
    }
}

/// Bezel, the screen while Android isn't showing (off / turning on / turning off), and the bar.
fn paint(hwnd: HWND, win: &Phone) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let (cw, ch) = client_size(hwnd);
        let dc = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, cw, ch);
        let old_bmp = SelectObject(dc, bmp.into());
        SetBkMode(dc, TRANSPARENT);
        let dpi = dpi_of(hwnd);
        let px = |v: i32| v * dpi as i32 / 96;
        let lay = win.layout(hwnd);

        fill(dc, &RECT { left: 0, top: 0, right: cw, bottom: ch }, BEZEL);
        fill(dc, &lay.screen, SCREEN_OFF);
        let showing = win.power == Power::On && win.has_frame;
        if !showing && win.power != Power::On {
            let s = lay.screen;
            let mid = (s.top + s.bottom) / 2;
            let (title, hint) = match &win.power {
                Power::Off => ("Phone is off", "Click to turn it on"),
                Power::Starting(msg) => (msg.as_str(), "Your apps and data are kept"),
                _ => ("Turning off…", "Saving your apps and data"),
            };
            let big = icon_font(dc, px(44));
            let glyph = char::from_u32(Btn::Power.glyph() as u32).unwrap_or('?').to_string();
            let color = if win.power == Power::Off { GLYPH } else { GLYPH_DIM };
            text(dc, &glyph, RECT { left: s.left, top: mid - px(96), right: s.right, bottom: mid - px(30) }, big, color);
            let _ = DeleteObject(big.into());
            let f1 = make_font("Segoe UI", px(17), FW_SEMIBOLD.0);
            let f2 = make_font("Segoe UI", px(13), FW_NORMAL.0);
            text(dc, title, RECT { left: s.left, top: mid - px(16), right: s.right, bottom: mid + px(12) }, f1, TEXT);
            text(dc, hint, RECT { left: s.left, top: mid + px(16), right: s.right, bottom: mid + px(40) }, f2, TEXT_DIM);
            let _ = DeleteObject(f1.into());
            let _ = DeleteObject(f2.into());
        }

        let glyphs = icon_font(dc, px(16));
        for (b, r) in lay.buttons {
            if win.pressed == Some(b) {
                round_fill(dc, &r, PRESSED, px(8));
            } else if win.hover == Some(b) {
                round_fill(dc, &r, HOVER, px(8));
            }
            let color = match b {
                Btn::Power if win.power == Power::On => POWER_ON,
                Btn::Rotate if win.rotating => GLYPH_DIM,
                _ if !b.needs_power() || win.power == Power::On => GLYPH,
                _ => GLYPH_DIM,
            };
            let g = char::from_u32(b.glyph() as u32).unwrap_or('?').to_string();
            text(dc, &g, r, glyphs, color);
        }
        let _ = DeleteObject(glyphs.into());

        let _ = BitBlt(hdc, 0, 0, cw, ch, Some(dc), 0, 0, SRCCOPY);
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
        if showing {
            if let Some(Presenter::Gdi(g)) = win.presenter.as_ref() {
                g.repaint(hwnd);
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

fn this(hwnd: HWND) -> Option<&'static mut Phone> {
    if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
        return None;
    }
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Phone;
    if p.is_null() { None } else { Some(unsafe { &mut *p }) }
}

/// Window size beyond the client area (caption and borders).
fn frame_extra(hwnd: HWND) -> (i32, i32) {
    let (mut wr, mut cr) = (RECT::default(), RECT::default());
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
        let _ = GetClientRect(hwnd, &mut cr);
    }
    ((wr.right - wr.left) - (cr.right - cr.left), (wr.bottom - wr.top) - (cr.bottom - cr.top))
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
                win.frames.pending.store(false, std::sync::atomic::Ordering::Release);
                let Some(frame) = win.frames.take() else { return LRESULT(0) };
                if win.power == Power::On && !win.rotating {
                    win.present_frame(hwnd, &frame);
                }
                win.frames.recycle(frame);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                paint(hwnd, win);
                LRESULT(0)
            }
            WM_SIZE => {
                let lay = win.layout(hwnd);
                if wp.0 as u32 != SIZE_MINIMIZED && win.has_frame && !win.suppress_zoom {
                    refit_with_turns(&mut win.presenter, hwnd, Some(lay.screen), win.turns);
                }
                move_tips(win.tip, hwnd, &lay);
                if wp.0 as u32 != SIZE_MINIMIZED && !win.in_size_move && !win.suppress_zoom && !win.rotating {
                    win.schedule_zoom(hwnd, 350);
                }
                invalidate(hwnd);
                LRESULT(0)
            }
            WM_ENTERSIZEMOVE => {
                win.in_size_move = true;
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                win.in_size_move = false;
                win.schedule_zoom(hwnd, 350);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == ZOOM_TIMER => {
                let _ = KillTimer(Some(hwnd), ZOOM_TIMER);
                if win.power == Power::On && !win.rotating && !IsIconic(hwnd).as_bool() {
                    ui_event(UiEvent::PhoneZoom { zoom: win.zoom(hwnd) });
                }
                LRESULT(0)
            }
            WM_SIZING => {
                // Keep the window shaped like the phone's screen so no empty bands appear.
                let r = &mut *(lp.0 as *mut RECT);
                let (bx, by) = frame_extra(hwnd);
                let m = metrics(dpi_of(hwnd));
                let shown = win.shown();
                let (fw, fh) = (shown.0.max(1) as i64, shown.1.max(1) as i64);
                let edge = wp.0 as u32;
                if edge == WMSZ_LEFT || edge == WMSZ_RIGHT {
                    let sw = ((r.right - r.left) - bx - 2 * m.pad).max(1) as i64;
                    let sh = (sw * fh / fw) as i32;
                    r.bottom = r.top + sh + 2 * m.pad + m.bar + by;
                } else {
                    let sh = ((r.bottom - r.top) - by - 2 * m.pad - m.bar).max(1) as i64;
                    let w = (sh * fw / fh) as i32 + 2 * m.pad + bx;
                    if edge == WMSZ_LEFT || edge == WMSZ_TOPLEFT || edge == WMSZ_BOTTOMLEFT {
                        r.left = r.right - w;
                    } else {
                        r.right = r.left + w;
                    }
                }
                LRESULT(1)
            }
            WM_GETMINMAXINFO => {
                let mmi = &mut *(lp.0 as *mut MINMAXINFO);
                let dpi = dpi_of(hwnd) as i32;
                mmi.ptMinTrackSize = POINT { x: 340 * dpi / 96, y: 340 * dpi / 96 };
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_ACTIVATE => {
                let active = (wp.0 & 0xffff) as u32 != WA_INACTIVE;
                ui_event(UiEvent::PhoneFocus { active });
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
                let lay = win.layout(hwnd);
                let on_button = lay.buttons.iter().find(|(_, r)| inside(r, pt)).map(|(b, _)| *b);
                let on_screen = inside(&lay.screen, pt);
                const PT_MOUSE: i32 = 4;
                if pi.pointerType.0 == PT_MOUSE {
                    let relayed = match pi.ButtonChangeType.0 {
                        1 => WM_LBUTTONDOWN,
                        2 => WM_LBUTTONUP,
                        _ => WM_MOUSEMOVE,
                    };
                    relay_tip(win.tip, hwnd, relayed, pt);
                    match pi.ButtonChangeType.0 {
                        1 => {
                            // left down
                            if let Some(b) = on_button {
                                win.pressed = Some(b);
                                SetCapture(hwnd);
                                invalidate(hwnd);
                            } else if on_screen && win.power == Power::On {
                                SetCapture(hwnd);
                                win.mouse_down = true;
                                let (x, y) = win.map(&lay, pt);
                                win.touch(0, x, y, 1);
                            } else if on_screen && win.power == Power::Off {
                                ui_event(UiEvent::PhonePower { on: true });
                            }
                        }
                        2 => {
                            // left up
                            if let Some(b) = win.pressed.take() {
                                let _ = ReleaseCapture();
                                invalidate(hwnd);
                                if on_button == Some(b) {
                                    win.click(hwnd, b, &lay);
                                }
                            } else if win.mouse_down {
                                let _ = ReleaseCapture();
                                win.mouse_down = false;
                                let (x, y) = win.map(&lay, pt);
                                win.touch(0, x, y, 0);
                            }
                        }
                        3 if on_screen && win.power == Power::On => {
                            // right down: long-press (context menu), like ChromeOS
                            win.right_down = Some(Instant::now());
                            let (x, y) = win.map(&lay, pt);
                            win.touch(1, x, y, 1);
                        }
                        4 => {
                            if let Some(t) = win.right_down.take() {
                                let held = t.elapsed();
                                let (x, y) = win.map(&lay, pt);
                                let up = InputEvent {
                                    r#type: Some(Ev::TouchEvent(TouchEvent {
                                        touches: vec![Touch { x, y, identifier: 1, pressure: 0, ..Default::default() }],
                                        display: 0,
                                    })),
                                };
                                let tx = win.input.clone();
                                if held >= LONG_PRESS {
                                    let _ = tx.send(up);
                                } else {
                                    super::spawn(async move {
                                        tokio::time::sleep(LONG_PRESS - held).await;
                                        let _ = tx.send(up);
                                    });
                                }
                            }
                        }
                        7 => win.key(KEY_BACK),    // XBUTTON1 (mouse back)
                        9 => win.key(KEY_FORWARD), // XBUTTON2 (mouse forward)
                        _ => {
                            if win.mouse_down && pi.pointerFlags.contains(POINTER_FLAG_FIRSTBUTTON) {
                                let (x, y) = win.map(&lay, pt);
                                win.touch(0, x, y, 1);
                            } else if win.pressed.is_none() {
                                win.set_hover(hwnd, on_button);
                            }
                        }
                    }
                } else {
                    // Touch & pen: real multi-touch. Identifier 2.. keeps clear of mouse slots.
                    if msg == WM_POINTERDOWN && win.pressed.is_none() {
                        if let Some(b) = on_button {
                            win.pressed = Some(b);
                            invalidate(hwnd);
                            return LRESULT(0);
                        }
                        if !on_screen {
                            return LRESULT(0);
                        }
                        if win.power == Power::Off {
                            ui_event(UiEvent::PhonePower { on: true });
                            return LRESULT(0);
                        }
                    }
                    if let Some(b) = win.pressed {
                        if msg == WM_POINTERUP {
                            win.pressed = None;
                            invalidate(hwnd);
                            if on_button == Some(b) {
                                win.click(hwnd, b, &lay);
                            }
                        }
                        return LRESULT(0);
                    }
                    let tid = 2 + (pi.pointerId % 8) as i32;
                    let (x, y) = win.map(&lay, pt);
                    if msg == WM_POINTERUP || !pi.pointerFlags.contains(POINTER_FLAG_INCONTACT) {
                        win.touch(tid, x, y, 0);
                    } else {
                        win.touch(tid, x, y, 1);
                    }
                }
                LRESULT(0)
            }
            WM_POINTERLEAVE => {
                win.set_hover(hwnd, None);
                if !win.tip.is_invalid() {
                    SendMessageW(win.tip, TTM_POP, None, None);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_POINTERWHEEL | WM_POINTERHWHEEL | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let notches = ((wp.0 >> 16) & 0xffff) as u16 as i16 as f32 / 120.0;
                let mut pt = POINT { x: (lp.0 & 0xffff) as u16 as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let lay = win.layout(hwnd);
                if win.power == Power::On && inside(&lay.screen, pt) {
                    let shown = win.shown();
                    let (x, y) = to_display(lay.screen, shown, pt);
                    let horizontal = msg == WM_POINTERHWHEEL || msg == WM_MOUSEHWHEEL;
                    if held(VK_CONTROL) && !horizontal {
                        let (native, turns) = (win.disp, win.turns);
                        let (w, h) = (shown.0 as i32, shown.1 as i32);
                        let map = move |x: f32, y: f32| {
                            to_native(((x.round() as i32).clamp(0, w - 1), (y.round() as i32).clamp(0, h - 1)), native, turns)
                        };
                        let size = (shown.0 as f32, shown.1 as f32);
                        win.pinch.wheel(notches, (x as f32, y as f32), size, 0, win.input.clone(), map);
                    } else {
                        let (v, h) = wheel_axes(notches, horizontal, held(VK_SHIFT));
                        ui_event(UiEvent::Scroll { pkg: None, x, y, v, h });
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
                if vk == VK_ESCAPE.0 {
                    if down {
                        win.key(KEY_BACK);
                    }
                    return LRESULT(0);
                }
                let scan = ((lp.0 >> 16) & 0xff) as i32 | if (lp.0 >> 24) & 1 == 1 { 0xe000 } else { 0 };
                if scan != 0 && win.power == Power::On {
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
            WM_DROPFILES => {
                let files: Vec<PathBuf> = super::manager::dropped_files(HDROP(wp.0 as *mut _))
                    .into_iter()
                    .filter(|p| super::manager::is_package_file(p))
                    .collect();
                if files.is_empty() {
                    super::ui::error_box("Android Phone", "Drop Android app files (.apk, .apks, .xapk, .apkm) to install them.");
                } else {
                    let _ = SetForegroundWindow(hwnd);
                    ui_event(UiEvent::PhoneInstall { files });
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                if !win.closing {
                    win.closing = true;
                    ui_event(UiEvent::PhoneClosed);
                }
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Phone;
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
            lpszClassName: w!("DroidportPhone"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

/// Screen size (client pixels) showing a `shown`-shaped display with its long side `long` pixels,
/// capped so the window fits in 90% of the work area `(ww, wh)`, given the frame's extra size.
fn screen_for(shown: (u32, u32), long: i32, (ww, wh): (i32, i32), (bx, by): (i32, i32), m: &Metrics) -> (i32, i32) {
    let (fw, fh) = (shown.0.max(1) as f32, shown.1.max(1) as f32);
    let mut k = long as f32 / fw.max(fh);
    let (max_w, max_h) = ((ww as f32 * 0.9) - (bx + 2 * m.pad) as f32, (wh as f32 * 0.9) - (by + 2 * m.pad + m.bar) as f32);
    k = k.min(max_w / fw).min(max_h / fh).max(0.05);
    ((fw * k).round() as i32, (fh * k).round() as i32)
}

/// Window size around a screen of `screen` client pixels.
fn window_around((sw, sh): (i32, i32), (bx, by): (i32, i32), m: &Metrics) -> (i32, i32) {
    (sw + 2 * m.pad + bx, sh + 2 * m.pad + m.bar + by)
}

/// The phone's screen at its default size on a monitor: portrait about as tall as the work
/// area allows, landscape the same screen turned.
fn default_screen(shown: (u32, u32), work: (i32, i32), extra: (i32, i32), m: &Metrics) -> (i32, i32) {
    let long = (work.1 as f32 * 0.86) as i32 - extra.1 - m.bar - 2 * m.pad;
    screen_for(shown, long.min(DEFAULT_SCREEN.1 as i32), work, extra, m)
}

/// Work area size and rectangle of the monitor showing `hwnd`.
fn work_area(hwnd: HWND) -> ((i32, i32), RECT) {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let r = mi.rcWork;
        ((r.right - r.left, r.bottom - r.top), r)
    }
}

/// Creates and shows the phone window. Frames start once the broker attaches Android's display.
pub fn create(frames: Arc<FrameShared>, input: UnboundedSender<InputEvent>, power: Power, turns: u8) -> Result<SendHwnd> {
    register_class();
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let (mut dpi, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;
        let (ww, wh) = (work.right - work.left, work.bottom - work.top);
        let style = WS_OVERLAPPEDWINDOW;
        let ex = WS_EX_APPWINDOW | WS_EX_ACCEPTFILES;
        let mut probe = RECT { left: 0, top: 0, right: 100, bottom: 100 };
        let _ = AdjustWindowRectExForDpi(&mut probe, style, false, ex, dpi);
        let extra = ((probe.right - probe.left) - 100, (probe.bottom - probe.top) - 100);
        let m = metrics(dpi);
        let shown = shown_size(DEFAULT_SCREEN, turns);
        let (w, h) = window_around(default_screen(shown, (ww, wh), extra, &m), extra, &m);
        let (x, y) = (work.left + (ww - w) / 2, work.top + ((wh - h) / 2).max(0));

        let state = Box::new(Phone {
            frames: frames.clone(),
            input,
            presenter: None,
            disp: DEFAULT_SCREEN,
            turns: turns % 4,
            power,
            has_frame: false,
            status: None,
            hover: None,
            pressed: None,
            mouse_down: false,
            right_down: None,
            closing: false,
            tip: HWND::default(),
            in_size_move: false,
            rotating: false,
            suppress_zoom: false,
            pinch: Arc::default(),
        });
        let hinst = GetModuleHandleW(None)?;
        let hwnd = CreateWindowExW(
            ex,
            w!("DroidportPhone"),
            w!("Android Phone"),
            style,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst.into()),
            Some(Box::into_raw(state) as *const _),
        )?;
        frames.set_hwnd(SendHwnd::from(hwnd));
        if let Err(e) = crate::shell::set_phone_identity(hwnd) {
            crate::warn!("phone identity: {e:#}");
        }
        for (kind, size) in [(ICON_BIG, 32), (ICON_SMALL, 16)] {
            if let Some(icon) = super::ui::icon_from_rgba(&super::ui::droidport_icon(size * dpi / 96)) {
                SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
            }
        }
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        if let Some(win) = this(hwnd) {
            win.update_title(hwnd);
            let lay = win.layout(hwnd);
            win.tip = create_tips(hwnd, &lay);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        Ok(SendHwnd::from(hwnd))
    }
}

/// Shows the phone's power state; anything but `On` replaces Android's picture with the
/// matching screen.
pub fn set_power(hwnd: SendHwnd, power: Power) {
    let h = hwnd.get();
    if let Some(win) = this(h) {
        if win.power == power || (win.power == Power::On && matches!(power, Power::Starting(_))) {
            // Boot progress can arrive after Android is already showing.
            return;
        }
        if power != Power::On {
            clear(&mut win.presenter);
            win.has_frame = false;
            win.rotating = false;
            unsafe {
                let _ = KillTimer(Some(h), ZOOM_TIMER);
            }
            if win.mouse_down {
                win.mouse_down = false;
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
        }
        win.power = power;
        win.update_title(h);
        if win.power == Power::On {
            // Android may have been left at another density (or none yet for this window size).
            win.schedule_zoom(h, 800);
        }
        invalidate(h);
    }
}

/// Atomically brings the phone window online at Android's aligned orientation and presents the
/// initial frame (when available), avoiding startup auto-rotation, sideways frames, and black gaps.
pub fn attach_ready(hwnd: SendHwnd, turns: u8, frame: Option<Frame>) {
    let h = hwnd.get();
    if let Some(win) = this(h) {
        win.rotating = false;
        win.power = Power::On;
        win.update_title(h);
        win.apply_rotation(h, turns, frame, true);
    }
}

/// Temporary title text (e.g. install progress); `None` restores the power state.
pub fn set_status(hwnd: SendHwnd, status: Option<String>) {
    let h = hwnd.get();
    if let Some(win) = this(h) {
        win.status = status;
        win.update_title(h);
    }
}

/// Finishes an orientation change after Android has settled at `turns`, reshaping the window
/// around its centre and presenting `frame` (or re-fitting the last frame without clearing to black).
pub fn complete_rotation(hwnd: SendHwnd, turns: u8, frame: Option<Frame>) {
    let h = hwnd.get();
    if let Some(win) = this(h) {
        win.rotating = false;
        win.apply_rotation(h, turns, frame, true);
    }
}

impl Phone {
    fn apply_rotation(&mut self, h: HWND, turns: u8, frame: Option<Frame>, recheck_zoom: bool) {
        let turns = turns % 4;
        if let Some(ref f) = frame {
            if (f.w, f.h) != self.disp {
                crate::info!("phone: frames now {}x{} (were {}x{})", f.w, f.h, self.disp.0, self.disp.1);
                self.disp = (f.w, f.h);
            }
        }
        let old = self.layout(h).screen;
        let reshape = self.turns % 2 != turns % 2;
        self.turns = turns;
        let shown = self.shown();
        unsafe {
            let _ = KillTimer(Some(h), ZOOM_TIMER);
            if reshape && !IsZoomed(h).as_bool() && !IsIconic(h).as_bool() {
                let mut wr = RECT::default();
                let _ = GetWindowRect(h, &mut wr);
                let ((ww, wh), work) = work_area(h);
                let m = metrics(dpi_of(h));
                let long = (old.right - old.left).max(old.bottom - old.top);
                let extra = frame_extra(h);
                let (w, wnd_h) = window_around(screen_for(shown, long, (ww, wh), extra, &m), extra, &m);
                let (cx, cy) = ((wr.left + wr.right) / 2, (wr.top + wr.bottom) / 2);
                let x = (cx - w / 2).clamp(work.left, (work.right - w).max(work.left));
                let y = (cy - wnd_h / 2).clamp(work.top, (work.bottom - wnd_h).max(work.top));
                self.suppress_zoom = true;
                let _ = SetWindowPos(h, None, x, y, w, wnd_h, SWP_NOZORDER | SWP_NOACTIVATE);
                self.suppress_zoom = false;
            }
        }
        let lay = self.layout(h);
        move_tips(self.tip, h, &lay);
        if self.power == Power::On {
            if let Some(frame) = frame {
                // Drop any stale pre-rotation frame still queued in shared memory so a trailing
                // WM_APP_FRAME cannot overwrite the freshly settled rotated frame.
                if let Some(stale) = self.frames.take() {
                    self.frames.recycle(stale);
                }
                self.present_frame(h, &frame);
            } else if self.has_frame {
                refit_with_turns(&mut self.presenter, h, Some(lay.screen), self.turns);
            }
            if recheck_zoom {
                self.schedule_zoom(h, 800);
            }
        }
        invalidate(h);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_is_letterboxed_above_the_bar() {
        let m = metrics(96);
        // A window wider than the phone: bands left and right, full height used.
        let r = fit_screen(800, 1000, &m, (1080, 1920));
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        assert_eq!(h, 1000 - m.bar - 2 * m.pad);
        assert!((w * 1920 - h * 1080).abs() <= 1920, "aspect kept: {w}x{h}");
        assert_eq!(r.left, (800 - w) / 2);
        // Rotated to landscape: bands above and below instead, still clear of the bar.
        let r = fit_screen(800, 1000, &m, (1920, 1080));
        assert_eq!(r.right - r.left, 800 - 2 * m.pad);
        assert!(r.bottom <= 1000 - m.bar);
    }

    #[test]
    fn clicks_map_to_display_pixels() {
        let screen = RECT { left: 10, top: 20, right: 10 + 540, bottom: 20 + 960 };
        let disp = (1080, 1920);
        assert_eq!(to_display(screen, disp, POINT { x: 10, y: 20 }), (0, 0));
        assert_eq!(to_display(screen, disp, POINT { x: 10 + 270, y: 20 + 480 }), (540, 960));
        assert_eq!(to_display(screen, disp, POINT { x: 549, y: 979 }), (1078, 1918));
        // A drag that leaves the screen stays on its edge.
        assert_eq!(to_display(screen, disp, POINT { x: -50, y: 5000 }), (0, 1919));
    }

    #[test]
    fn rotated_clicks_land_on_the_pixel_shown_there() {
        // Every pixel of the turned picture must map back to the native pixel drawn there.
        let native = (3u32, 2u32);
        let ids: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 255]).collect();
        for turns in 0..4u8 {
            let mut shown_px = Vec::new();
            let (sw, sh) = crate::host::render::rotate_ccw(&ids, native.0, native.1, turns, &mut shown_px);
            assert_eq!((sw, sh), shown_size(native, turns));
            for v in 0..sh as i32 {
                for u in 0..sw as i32 {
                    let id = shown_px[((v * sw as i32 + u) * 4) as usize] as i32;
                    assert_eq!(to_native((u, v), native, turns), (id % 3, id / 3), "turns {turns} at ({u},{v})");
                }
            }
        }
    }
}
