//! The setup window: what opens when someone runs the downloaded `Droidport.exe`.
//!
//! One click installs Droidport for the current user, downloads Android (Google's emulator and
//! the newest Android with Google Play, once the user accepts Google's license for them), turns
//! on the Windows feature Android needs if it is off (then offers to restart), and opens the
//! phone. The same window updates an installed Droidport, or finishes setting up Android.
//!
//! It is drawn entirely by Droidport: shapes anti-aliased with tiny-skia, text with GDI
//! (ClearType) on top, double-buffered. Every text block is measured before it is placed, so
//! nothing is clipped at any DPI or text size.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;

use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path, PathBuilder, Pixmap, PixmapPaint,
    Point, RadialGradient, SpreadMode, Stroke, Transform,
};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleDC, CreateDIBSection,
    CreateFontIndirectW, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, EndPaint, GetMonitorInfoW,
    GetTextFaceW, HDC, HFONT, InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    PAINTSTRUCT, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_RETURN,
    VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};

use crate::plan::{Plan, Severity, Store};
use crate::probe::HostInfo;
use crate::state::State;
use crate::{install, paths, sdk, setup};

/// What the window does.
#[derive(Clone, Debug, Default)]
pub struct Job {
    /// Copy this program into place (install, or update the installed one).
    pub install: bool,
    /// The installed version this replaces.
    pub update_from: Option<String>,
    /// Get Android (it isn't set up yet).
    pub android: bool,
}

const LICENSE_URL: &str = "https://developer.android.com/studio/terms";
const WM_APP_JOB: u32 = WM_APP + 40;
const WM_MOUSELEAVE: u32 = 0x02A3;
const ANIM_TIMER: usize = 1;

// Layout, in 96-dpi units.
const WIDTH: f32 = 600.0;
const HEIGHT: f32 = 580.0;
const HEADER: f32 = 128.0;
const FOOTER: f32 = 76.0;
const PAD: f32 = 36.0;

// Palette (0xRRGGBB).
const HEADER_TOP: u32 = 0x0B1220;
const HEADER_BOTTOM: u32 = 0x132A46;
const GLOW: u32 = 0x3DDC84;
const ON_DARK: u32 = 0xFFFFFF;
const ON_DARK_DIM: u32 = 0xA9B8CC;
const BG: u32 = 0xFFFFFF;
const FOOTER_BG: u32 = 0xF7F9FC;
const DIVIDER: u32 = 0xE3E8EF;
const TEXT: u32 = 0x0F172A;
const TEXT_2: u32 = 0x475569;
const TEXT_3: u32 = 0x7A8699;
const CARD: u32 = 0xF7F9FC;
const CARD_EDGE: u32 = 0xE3E8EF;
const ACCENT: u32 = 0x15803D;
const ACCENT_HOVER: u32 = 0x166534;
const ACCENT_PRESSED: u32 = 0x14532D;
const ACCENT_SOFT: u32 = 0xDCFCE7;
const OK: u32 = 0x16A34A;
const WARN: u32 = 0xD97706;
const BAD: u32 = 0xDC2626;
const BAD_SOFT: u32 = 0xFEF2F2;
const BAD_EDGE: u32 = 0xFECACA;
const DISABLED: u32 = 0xCBD5E1;
const PENDING: u32 = 0xCBD5E1;
const TRACK: u32 = 0xE3E8EF;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Primary,
    Secondary,
    Accept,
    License,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Ok,
    Warn,
    Bad,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Welcome,
    Working,
    Restart,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StepKind {
    Install,
    Download,
    Prepare,
    Hypervisor,
    Open,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Pending,
    Active,
    Done,
    Failed,
}

struct Step {
    kind: StepKind,
    label: String,
    state: StepState,
}

struct Fonts {
    brand: HFONT,
    tagline: HFONT,
    h1: HFONT,
    body: HFONT,
    body_bold: HFONT,
    small: HFONT,
    small_link: HFONT,
    button: HFONT,
}

impl Fonts {
    fn new(dpi: u32) -> Fonts {
        let px = |v: f32| (v * dpi as f32 / 96.0).round() as i32;
        let display = face(&["Segoe UI Variable Display", "Segoe UI"]);
        let text = face(&["Segoe UI Variable Text", "Segoe UI"]);
        Fonts {
            brand: font(&display, px(28.0), 600),
            tagline: font(&text, px(14.5), 400),
            h1: font(&display, px(21.0), 600),
            body: font(&text, px(14.5), 400),
            body_bold: font(&text, px(14.5), 600),
            small: font(&text, px(12.5), 400),
            small_link: font(&text, px(12.5), 600),
            button: font(&text, px(14.0), 600),
        }
    }

    fn all(&self) -> [HFONT; 8] {
        [self.brand, self.tagline, self.h1, self.body, self.body_bold, self.small, self.small_link, self.button]
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in self.all() {
            unsafe {
                let _ = DeleteObject(f.into());
            }
        }
    }
}

fn font(face: &str, px: i32, weight: i32) -> HFONT {
    let mut lf = LOGFONTW { lfHeight: -px, lfWeight: weight, lfQuality: CLEARTYPE_QUALITY, ..Default::default() };
    for (i, c) in face.encode_utf16().take(31).enumerate() {
        lf.lfFaceName[i] = c;
    }
    unsafe { CreateFontIndirectW(&lf) }
}

/// The first installed face of `faces` (Segoe UI Variable is Windows 11's; Segoe UI is everywhere).
fn face(faces: &[&str]) -> String {
    unsafe {
        let dc = CreateCompatibleDC(None);
        for f in faces {
            let h = font(f, 12, 400);
            let old = SelectObject(dc, h.into());
            let mut buf = [0u16; 64];
            let n = GetTextFaceW(dc, Some(&mut buf)).max(0) as usize;
            SelectObject(dc, old);
            let _ = DeleteObject(h.into());
            if String::from_utf16_lossy(&buf[..n.min(64)]).trim_end_matches('\0').eq_ignore_ascii_case(f) {
                let _ = DeleteDC(dc);
                return f.to_string();
            }
        }
        let _ = DeleteDC(dc);
    }
    faces.last().copied().unwrap_or("Segoe UI").to_string()
}

struct Ui {
    hwnd: HWND,
    dpi: u32,
    fonts: Fonts,
    job: Job,
    plan: Plan,
    checks: Vec<(Mark, String)>,
    blocked: bool,
    needs_license: bool,
    accepted: bool,
    page: Page,
    steps: Vec<Step>,
    /// Download progress 0..1; None while the current step can't tell (spinner bar).
    progress: Option<f32>,
    detail: String,
    error: Option<String>,
    working: bool,
    started: Instant,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    focus: Option<Hit>,
    show_focus: bool,
    /// Interactive areas from the last paint: what, where, enabled.
    hits: Vec<(Hit, RECT, bool)>,
    icon: Option<Pixmap>,
    /// The window was fitted to its first page.
    sized: bool,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}
static WINDOW: AtomicIsize = AtomicIsize::new(0);
type UiJob = Box<dyn FnOnce() + Send>;
static JOBS: Mutex<VecDeque<UiJob>> = Mutex::new(VecDeque::new());

/// Runs `f` on the window's thread.
fn post(f: impl FnOnce() + Send + 'static) {
    JOBS.lock().unwrap().push_back(Box::new(f));
    let h = WINDOW.load(Ordering::Acquire);
    unsafe {
        let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_JOB, WPARAM(0), LPARAM(0));
    }
}

/// Never call a message box (or anything that dispatches messages) inside `with`.
fn with<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|u| u.try_borrow_mut().ok()?.as_mut().map(f))
}

fn redraw() {
    let h = WINDOW.load(Ordering::Acquire);
    unsafe {
        let _ = InvalidateRect(Some(HWND(h as *mut _)), None, false);
    }
}

/// "This PC" checks, and whether something stops Android from running here at all.
fn this_pc(host: &HostInfo, plan: &Plan, phone_mb: u32) -> (Vec<(Mark, String)>, bool) {
    let mut out = Vec::new();
    for i in plan.issues.iter().filter(|i| i.severity == Severity::Blocker) {
        if plan.hypervisor_feature_missing && i.message.contains("Hypervisor Platform") {
            continue;
        }
        out.push((Mark::Bad, format!("{}{}", i.message, i.fix.as_deref().map(|f| format!(" {f}")).unwrap_or_default())));
    }
    let blocked = !out.is_empty();
    if blocked {
        return (out, true);
    }
    let os = host.os_name.split(" (").next().unwrap_or(&host.os_name).to_string();
    out.push((Mark::Ok, os));
    let gb = host.total_ram_mb as f64 / 1024.0;
    out.push((if gb < 7.5 { Mark::Warn } else { Mark::Ok }, format!("{gb:.0} GB memory · phone gets {} GB", phone_mb / 1024)));
    out.push((Mark::Ok, format!("{:.0} GB free disk space", host.free_disk_mb as f64 / 1024.0)));
    out.push(if plan.hypervisor_feature_missing {
        (Mark::Warn, "Hypervisor Platform: turned on by setup".into())
    } else {
        (Mark::Ok, "Virtualization is on".into())
    });
    out.push(match host.hardware_gpu() {
        Some(g) => (Mark::Ok, g.name.trim().replace("(TM)", "").replace("(R)", "")),
        None => (Mark::Warn, "No graphics card: slower graphics".into()),
    });
    (out, false)
}

fn steps_for(job: &Job, hypervisor: bool) -> Vec<Step> {
    let mut v = Vec::new();
    let mut add = |kind, label: &str| v.push(Step { kind, label: label.into(), state: StepState::Pending });
    if job.install {
        add(StepKind::Install, if job.update_from.is_some() { "Update Droidport" } else { "Install Droidport" });
    }
    if job.android {
        add(StepKind::Download, "Download Android with Google Play");
        add(StepKind::Prepare, "Prepare the phone");
    }
    if hypervisor {
        add(StepKind::Hypervisor, "Turn on Windows Hypervisor Platform");
    }
    add(StepKind::Open, "Open Android Phone");
    v
}

/// Shows the window and runs it until it closes. When the job finishes, the phone opens.
pub fn run(job: Job) {
    let host = crate::probe::probe();
    let plan = crate::plan::plan(&host, Store::Play);
    let st = State::load();
    let reusable = plan.runtime.as_ref().is_some_and(|r| r.tag == Store::Play.tag());
    let needs_license = job.android && !setup::android_ready(&st) && !reusable;
    // A phone set up before keeps its memory; a new one gets the plan's.
    let phone_mb = st.profile.as_ref().map_or(plan.profile.memory_mb, |p| p.memory_mb);
    let (checks, blocked) = this_pc(&host, &plan, phone_mb);
    // An update shows what it keeps instead of the PC checks.
    let checks = if job.update_from.is_some() && !job.android && !blocked {
        vec![
            (Mark::Ok, "Your Android phone, its apps and their data".to_string()),
            (Mark::Ok, "Phone settings: memory, processors, storage, camera and clipboard".to_string()),
            (Mark::Ok, "Start Menu entries, pinned apps and file associations".to_string()),
        ]
    } else {
        checks
    };
    let blocked = blocked && (job.android || job.update_from.is_none());
    let title = match (&job.update_from, job.install) {
        (Some(_), _) => "Update Droidport",
        (None, true) => "Install Droidport",
        (None, false) => "Set up Droidport",
    };
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("DroidportSetup"),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let mon = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let (mut dpi, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let px = |v: f32| (v * dpi as f32 / 96.0).round() as i32;
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let ex = WS_EX_APPWINDOW;
        let mut rc = RECT { left: 0, top: 0, right: px(WIDTH), bottom: px(HEIGHT) };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, ex, dpi);
        let (ww, wh) = (rc.right - rc.left, rc.bottom - rc.top);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;
        let (x, y) = (work.left + (work.right - work.left - ww) / 2, work.top + (work.bottom - work.top - wh) / 2);
        let Ok(hwnd) = CreateWindowExW(ex, w!("DroidportSetup"), &HSTRING::from(title), style, x, y, ww, wh, None, None, Some(hinst.into()), None)
        else {
            return;
        };
        WINDOW.store(hwnd.0 as isize, Ordering::Release);
        // The title bar takes the header's color, so the window reads as one dark band on top.
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        let caption = cref(HEADER_TOP);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
        let caption_text = cref(ON_DARK);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &caption_text as *const _ as *const _, 4);
        if let Some(icon) = super::ui::icon_from_rgba(&super::ui::droidport_icon(32 * dpi / 96)) {
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(icon.0 as isize)));
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(icon.0 as isize)));
        }
        let hypervisor = plan.hypervisor_feature_missing;
        let steps = steps_for(&job, hypervisor);
        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                hwnd,
                dpi,
                fonts: Fonts::new(dpi),
                job,
                plan,
                checks,
                blocked,
                needs_license,
                accepted: false,
                page: Page::Welcome,
                steps,
                progress: None,
                detail: String::new(),
                error: None,
                working: false,
                started: Instant::now(),
                hover: None,
                pressed: None,
                focus: None,
                show_focus: false,
                hits: Vec::new(),
                icon: icon_pixmap((52.0 * dpi as f32 / 96.0).round() as u32),
                sized: false,
            })
        });
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn icon_pixmap(size: u32) -> Option<Pixmap> {
    let img = super::ui::droidport_icon(size.max(16));
    let mut data = Vec::with_capacity(img.as_raw().len());
    for p in img.pixels() {
        let a = p[3] as u16;
        data.extend_from_slice(&[(p[0] as u16 * a / 255) as u8, (p[1] as u16 * a / 255) as u8, (p[2] as u16 * a / 255) as u8, p[3]]);
    }
    Pixmap::from_vec(data, tiny_skia::IntSize::from_wh(img.width(), img.height())?)
}

// ---------------------------------------------------------------------------------------------
// The work, on a background thread.

fn set_step(kind: StepKind, state: StepState) {
    post(move || {
        with(|u| {
            for s in &mut u.steps {
                if s.kind == kind {
                    s.state = state;
                }
            }
            if state == StepState::Active {
                u.progress = None;
                u.detail.clear();
            }
        });
        redraw();
    });
}

fn set_detail(text: String, progress: Option<f32>) {
    post(move || {
        with(|u| {
            u.detail = text;
            u.progress = progress;
        });
        redraw();
    });
}

fn download_detail(done: u64, total: u64, rate: f64) -> String {
    let left = if rate > 1.0 { (total.saturating_sub(done)) as f64 / rate } else { f64::INFINITY };
    let eta = if !left.is_finite() {
        String::new()
    } else if left < 60.0 {
        " · less than a minute left".into()
    } else {
        format!(" · about {} min left", (left / 60.0).ceil() as u64)
    };
    format!("{} of {} · {}/s{eta}", sdk::human(done), sdk::human(total), sdk::human(rate as u64))
}

/// Starts (or retries) the job.
fn start() {
    let Some((job, plan)) = with(|u| {
        if u.working || u.blocked {
            return None;
        }
        u.working = true;
        u.page = Page::Working;
        u.error = None;
        u.progress = None;
        u.detail.clear();
        u.focus = None;
        for s in &mut u.steps {
            if s.state != StepState::Done {
                s.state = StepState::Pending;
            }
        }
        unsafe {
            SetTimer(Some(u.hwnd), ANIM_TIMER, 30, None);
        }
        Some((u.job.clone(), u.plan.clone()))
    })
    .flatten() else {
        return;
    };
    redraw();
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(rt) => rt,
            Err(e) => return post(move || failed(&format!("{e:#}"))),
        };
        let result = rt.block_on(async {
            if job.install {
                set_step(StepKind::Install, StepState::Active);
                install::install(|s| set_detail(s.to_string(), None)).await?;
                set_step(StepKind::Install, StepState::Done);
            }
            if job.android {
                set_step(StepKind::Download, StepState::Active);
                let mut preparing = false;
                setup::prepare(&plan, Store::Play, None, false, |_| Ok(true), |step| match step {
                    setup::Step::Status(s) if s.starts_with("Preparing") => {
                        if !preparing {
                            preparing = true;
                            set_step(StepKind::Download, StepState::Done);
                            set_step(StepKind::Prepare, StepState::Active);
                        }
                        set_detail(s, None);
                    }
                    setup::Step::Status(s) => set_detail(s, None),
                    setup::Step::Download { done, total, .. } if done >= total && total > 0 => {
                        set_detail("Unpacking Android…".into(), None)
                    }
                    setup::Step::Download { done, total, rate } => {
                        set_detail(download_detail(done, total, rate), Some(done as f32 / total.max(1) as f32))
                    }
                })
                .await?;
                set_step(StepKind::Download, StepState::Done);
                set_step(StepKind::Prepare, StepState::Done);
            }
            anyhow::Ok(())
        });
        drop(rt);
        if let Err(e) = result {
            crate::warn!("setup: {e:#}");
            let text = format!("{e:#}");
            return post(move || failed(&text));
        }
        if plan.hypervisor_feature_missing {
            set_step(StepKind::Hypervisor, StepState::Active);
            set_detail("Approve the administrator prompt from Windows…".into(), None);
            match setup::enable_hypervisor_platform() {
                Ok(true) => {
                    set_step(StepKind::Hypervisor, StepState::Done);
                    post(restart_needed);
                }
                Ok(false) => post(|| failed("Windows could not turn on Hypervisor Platform. If your organization manages this PC, ask IT to turn it on.")),
                Err(e) => {
                    let text = format!("{e:#}");
                    post(move || failed(&text));
                }
            }
            return;
        }
        set_step(StepKind::Open, StepState::Active);
        set_detail("Starting Android for the first time can take a few minutes; the phone shows its progress.".into(), None);
        post(finished);
    });
}

fn failed(text: &str) {
    with(|u| {
        u.working = false;
        u.error = Some(text.to_string());
        u.progress = None;
        for s in &mut u.steps {
            if s.state == StepState::Active {
                s.state = StepState::Failed;
            }
        }
        unsafe {
            let _ = KillTimer(Some(u.hwnd), ANIM_TIMER);
        }
    });
    redraw();
}

/// Done: the phone opens and turns on (from the installed program), and this window closes.
fn finished() {
    let exe = paths::gui_exe();
    if let Err(e) = std::process::Command::new(&exe).args(["phone", "start"]).spawn() {
        crate::warn!("opening the phone: {e}");
    }
    with(|u| {
        for s in &mut u.steps {
            s.state = StepState::Done;
        }
        u.working = false;
    });
    redraw();
    // Long enough to see every step ticked off.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(1400));
        post(close);
    });
}

fn restart_needed() {
    with(|u| {
        u.working = false;
        u.page = Page::Restart;
        u.focus = None;
        unsafe {
            let _ = KillTimer(Some(u.hwnd), ANIM_TIMER);
        }
    });
    redraw();
}

fn close() {
    if let Some(h) = with(|u| u.hwnd) {
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

fn cancel() {
    let Some((hwnd, working)) = with(|u| (u.hwnd, u.working)) else { return };
    if working {
        let text = "Stop setting up Droidport?\n\nA download continues where it stopped the next time you open Droidport.";
        let answer = unsafe { MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("Droidport"), MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2) };
        if answer == IDYES {
            std::process::exit(0);
        }
        return;
    }
    close();
}

fn activate(hit: Hit) {
    let Some((page, enabled, error)) = with(|u| {
        let enabled = u.hits.iter().any(|(h, _, e)| *h == hit && *e);
        (u.page, enabled, u.error.is_some())
    }) else {
        return;
    };
    if !enabled {
        return;
    }
    match (page, hit) {
        (_, Hit::Accept) => {
            with(|u| u.accepted = !u.accepted);
            redraw();
        }
        (_, Hit::License) => unsafe {
            ShellExecuteW(None, w!("open"), &HSTRING::from(LICENSE_URL), None, None, SW_SHOWNORMAL);
        },
        (Page::Welcome, Hit::Primary) => start(),
        (Page::Working, Hit::Primary) if error => start(),
        (Page::Restart, Hit::Primary) => {
            setup::restart_windows();
            close();
        }
        (Page::Restart, Hit::Secondary) => close(),
        (_, Hit::Secondary) => cancel(),
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Drawing.

const fn cref(c: u32) -> COLORREF {
    COLORREF(((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff))
}

fn color(c: u32) -> Color {
    Color::from_rgba8((c >> 16) as u8, (c >> 8) as u8, c as u8, 255)
}

fn paint_of(c: u32) -> Paint<'static> {
    let mut p = Paint { anti_alias: true, ..Default::default() };
    p.set_color(color(c));
    p
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    let k = r * 0.447_715; // 1 - 0.552285: cubic Bézier circle
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - k, y, x + w, y + k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - k, x + w - k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + k, y + h, x, y + h - k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + k, x + k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn circle(cx: f32, cy: f32, r: f32) -> Option<Path> {
    PathBuilder::from_circle(cx, cy, r)
}

fn polyline(points: &[(f32, f32)]) -> Option<Path> {
    let mut pb = PathBuilder::new();
    let (first, rest) = points.split_first()?;
    pb.move_to(first.0, first.1);
    for p in rest {
        pb.line_to(p.0, p.1);
    }
    pb.finish()
}

fn arc(cx: f32, cy: f32, r: f32, start: f32, sweep: f32) -> Option<Path> {
    let n = 40;
    let pts: Vec<(f32, f32)> =
        (0..=n).map(|i| start + sweep * i as f32 / n as f32).map(|a| (cx + r * a.cos(), cy + r * a.sin())).collect();
    polyline(&pts)
}

struct Canvas {
    pm: Pixmap,
    s: f32,
}

impl Canvas {
    fn fill(&mut self, path: Option<Path>, c: u32) {
        if let Some(p) = path {
            self.pm.fill_path(&p, &paint_of(c), FillRule::Winding, Transform::identity(), None);
        }
    }

    fn stroke(&mut self, path: Option<Path>, c: u32, width: f32) {
        if let Some(p) = path {
            let st = Stroke { width: width * self.s, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() };
            self.pm.stroke_path(&p, &paint_of(c), &st, Transform::identity(), None);
        }
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: u32) {
        if let Some(r) = tiny_skia::Rect::from_xywh(x, y, w, h) {
            self.pm.fill_rect(r, &paint_of(c), Transform::identity(), None);
        }
    }

    /// A status badge: filled circle with a check, an exclamation mark or a cross.
    fn badge(&mut self, cx: f32, cy: f32, r: f32, mark: Mark) {
        let c = match mark {
            Mark::Ok => OK,
            Mark::Warn => WARN,
            Mark::Bad => BAD,
        };
        self.fill(circle(cx, cy, r), c);
        let w = 2.0;
        match mark {
            Mark::Ok => self.stroke(polyline(&[(cx - 0.42 * r, cy + 0.02 * r), (cx - 0.12 * r, cy + 0.32 * r), (cx + 0.45 * r, cy - 0.3 * r)]), ON_DARK, w),
            Mark::Warn => {
                self.stroke(polyline(&[(cx, cy - 0.45 * r), (cx, cy + 0.1 * r)]), ON_DARK, w);
                self.fill(circle(cx, cy + 0.42 * r, 0.13 * r.max(6.0)), ON_DARK);
            }
            Mark::Bad => {
                let d = 0.32 * r;
                self.stroke(polyline(&[(cx - d, cy - d), (cx + d, cy + d)]), ON_DARK, w);
                self.stroke(polyline(&[(cx - d, cy + d), (cx + d, cy - d)]), ON_DARK, w);
            }
        }
    }
}

struct Text {
    s: String,
    font: HFONT,
    color: u32,
    rect: RECT,
    flags: DRAW_TEXT_FORMAT,
}

fn measure(dc: HDC, font: HFONT, s: &str, width: i32, single: bool) -> (i32, i32) {
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let mut rc = RECT { left: 0, top: 0, right: width, bottom: 0 };
    let flags = DT_CALCRECT | DT_NOPREFIX | if single { DT_SINGLELINE } else { DT_WORDBREAK };
    unsafe {
        let old = SelectObject(dc, font.into());
        DrawTextW(dc, &mut buf, &mut rc, flags);
        SelectObject(dc, old);
    }
    (rc.right - rc.left, rc.bottom - rc.top)
}

/// Distance between lines of a paragraph: GDI's own line height is tight for reading, so
/// paragraphs get about 1.5 times the font size, like a well-set page.
fn line_step(dc: HDC, font: HFONT) -> f32 {
    use windows::Win32::Graphics::Gdi::{GetTextMetricsW, TEXTMETRICW};
    let mut tm = TEXTMETRICW::default();
    unsafe {
        let old = SelectObject(dc, font.into());
        let _ = GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
    }
    (tm.tmHeight as f32 * 1.22).round()
}

/// Greedy word wrap with the font's real widths.
fn wrap(dc: HDC, font: HFONT, s: &str, width: i32) -> Vec<String> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::GetTextExtentPoint32W;
    let measure = |t: &str| {
        let w: Vec<u16> = t.encode_utf16().collect();
        let mut size = SIZE::default();
        unsafe {
            let _ = GetTextExtentPoint32W(dc, &w, &mut size);
        }
        size.cx
    };
    let mut lines = Vec::new();
    unsafe {
        let old = SelectObject(dc, font.into());
        for para in s.split('\n') {
            let mut line = String::new();
            for word in para.split_whitespace() {
                let candidate = if line.is_empty() { word.to_string() } else { format!("{line} {word}") };
                if line.is_empty() || measure(&candidate) <= width {
                    line = candidate;
                } else {
                    lines.push(std::mem::take(&mut line));
                    line = word.to_string();
                }
            }
            lines.push(line);
        }
        SelectObject(dc, old);
    }
    lines
}

/// Queues a wrapped paragraph at (`x`, `y`); returns its height.
fn block(texts: &mut Vec<Text>, dc: HDC, font: HFONT, color: u32, s: &str, x: f32, y: f32, width: f32) -> f32 {
    let step = line_step(dc, font);
    let lines = wrap(dc, font, s, width as i32);
    for (i, line) in lines.iter().enumerate() {
        texts.push(Text { s: line.clone(), font, color, rect: r(x, y + i as f32 * step, width, step), flags: DT_SINGLELINE | DT_VCENTER });
    }
    lines.len() as f32 * step
}

fn r(x: f32, y: f32, w: f32, h: f32) -> RECT {
    RECT { left: x.round() as i32, top: y.round() as i32, right: (x + w).round() as i32, bottom: (y + h).round() as i32 }
}

fn paint(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let overflow = with(|u| {
            let needed = render(u, hdc);
            // The first layout fits the window to its content both ways; later only growing
            // is allowed, so the window doesn't jump between pages.
            let first = !std::mem::replace(&mut u.sized, true);
            if needed > 0 || (first && needed < -6) { needed } else { 0 }
        })
        .unwrap_or(0);
        let _ = EndPaint(hwnd, &ps);
        if overflow != 0 {
            // Taller content (long error, large text setting): grow, staying on the screen.
            let mut wr = RECT::default();
            let _ = GetWindowRect(hwnd, &mut wr);
            let mon = windows::Win32::Graphics::Gdi::MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut mi);
            let h = (wr.bottom - wr.top + overflow).min(mi.rcWork.bottom - mi.rcWork.top);
            let top = wr.top.min(mi.rcWork.bottom - h).max(mi.rcWork.top);
            let _ = SetWindowPos(hwnd, None, wr.left, top, wr.right - wr.left, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// Draws the window; returns how many pixels taller it needs to be to fit its content.
fn render(u: &mut Ui, hdc: HDC) -> i32 {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(u.hwnd, &mut rc);
    }
    let (cw, ch) = (rc.right - rc.left, rc.bottom - rc.top);
    let Some(pm) = Pixmap::new(cw.max(1) as u32, ch.max(1) as u32) else { return 0 };
    let s = u.dpi as f32 / 96.0;
    let mut cv = Canvas { pm, s };
    let mut texts: Vec<Text> = Vec::new();
    let mut hits: Vec<(Hit, RECT, bool)> = Vec::new();
    let needed;
    unsafe {
        let mem = CreateCompatibleDC(Some(hdc));
        let (cwf, chf) = (cw as f32, ch as f32);
        let pad = PAD * s;
        let inner = cwf - 2.0 * pad;

        // Header: deep navy gradient, a soft green glow behind the icon, brand and tagline.
        cv.pm.fill(color(BG));
        let header_h = HEADER * s;
        if let (Some(rect), Some(shader)) = (
            tiny_skia::Rect::from_xywh(0.0, 0.0, cwf, header_h),
            LinearGradient::new(
                Point::from_xy(0.0, 0.0),
                Point::from_xy(cwf, header_h),
                vec![GradientStop::new(0.0, color(HEADER_TOP)), GradientStop::new(1.0, color(HEADER_BOTTOM))],
                SpreadMode::Pad,
                Transform::identity(),
            ),
        ) {
            let p = Paint { shader, anti_alias: true, ..Default::default() };
            cv.pm.fill_rect(rect, &p, Transform::identity(), None);
        }
        let icon_size = 52.0 * s;
        let (ix, iy) = (pad, (header_h - icon_size) / 2.0);
        let mut glow = color(GLOW);
        glow.set_alpha(0.28);
        let mut clear = color(GLOW);
        clear.set_alpha(0.0);
        if let (Some(rect), Some(shader)) = (
            tiny_skia::Rect::from_xywh(0.0, 0.0, cwf, header_h),
            RadialGradient::new(
                Point::from_xy(ix + icon_size / 2.0, iy + icon_size / 2.0),
                0.0,
                Point::from_xy(ix + icon_size / 2.0, iy + icon_size / 2.0),
                150.0 * s,
                vec![GradientStop::new(0.0, glow), GradientStop::new(1.0, clear)],
                SpreadMode::Pad,
                Transform::identity(),
            ),
        ) {
            let p = Paint { shader, anti_alias: true, ..Default::default() };
            cv.pm.fill_rect(rect, &p, Transform::identity(), None);
        }
        if let Some(icon) = &u.icon {
            cv.pm.draw_pixmap(ix.round() as i32, iy.round() as i32, icon.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
        let tx = ix + icon_size + 18.0 * s;
        let (_, bh) = measure(mem, u.fonts.brand, "Droidport", 400, true);
        let (_, th) = measure(mem, u.fonts.tagline, "Ag", 400, true);
        let gap = 4.0 * s;
        let block_h = bh as f32 + gap + th as f32;
        let by = (header_h - block_h) / 2.0;
        texts.push(Text { s: "Droidport".into(), font: u.fonts.brand, color: ON_DARK, rect: r(tx, by, cwf - tx - pad, bh as f32), flags: DT_SINGLELINE });
        texts.push(Text {
            s: "Android with Google Play, on your PC".into(),
            font: u.fonts.tagline,
            color: ON_DARK_DIM,
            rect: r(tx, by + bh as f32 + gap, cwf - tx - pad, th as f32),
            flags: DT_SINGLELINE,
        });
        texts.push(Text {
            s: format!("Version {}", env!("CARGO_PKG_VERSION")),
            font: u.fonts.small,
            color: ON_DARK_DIM,
            rect: r(pad, 16.0 * s, cwf - 2.0 * pad, 20.0 * s),
            flags: DT_SINGLELINE | DT_RIGHT,
        });

        // Footer band.
        let footer_top = chf - FOOTER * s;
        cv.rect(0.0, footer_top, cwf, chf - footer_top, FOOTER_BG);
        cv.rect(0.0, footer_top, cwf, s.max(1.0), DIVIDER);

        // Body.
        let mut y = header_h + 26.0 * s;
        let heading = |u: &Ui| -> (String, String) {
            match u.page {
                Page::Welcome => match (&u.job.update_from, u.job.install) {
                    (Some(from), _) => (
                        "Update Droidport".into(),
                        if from == env!("CARGO_PKG_VERSION") {
                            format!("This replaces the installed copy of Droidport {from}. The phone turns off and on again, and everything below is kept.")
                        } else {
                            format!(
                                "Droidport {from} is installed; this is version {}. The phone turns off and on again, and \
                                 everything below is kept.",
                                env!("CARGO_PKG_VERSION")
                            )
                        },
                    ),
                    (None, true) => (
                        "Install Droidport".into(),
                        "Android with Google Play in a window you can turn on and off, like a phone. Your Android apps also \
                         get Start Menu entries and windows of their own."
                            .into(),
                    ),
                    (None, false) => ("Finish setting up".into(), "Droidport is installed. Android itself still needs to be set up.".into()),
                },
                Page::Working if u.error.is_some() => ("Setup didn't finish".into(), String::new()),
                Page::Working if u.steps.iter().all(|s| s.state == StepState::Done) => ("All set".into(), String::new()),
                Page::Working => (
                    if u.job.update_from.is_some() { "Updating Droidport" } else { "Setting up Droidport" }.into(),
                    String::new(),
                ),
                Page::Restart => (
                    "Restart to finish".into(),
                    "Windows Hypervisor Platform is now on. Android can run after Windows restarts; everything else is \
                     ready. After the restart, open Android Phone from the Start Menu."
                        .into(),
                ),
            }
        };
        let (h1, para) = heading(u);
        let (_, hh) = measure(mem, u.fonts.h1, &h1, inner as i32, true);
        texts.push(Text { s: h1, font: u.fonts.h1, color: TEXT, rect: r(pad, y, inner, hh as f32), flags: DT_SINGLELINE });
        y += hh as f32 + 10.0 * s;
        if !para.is_empty() {
            y += block(&mut texts, mem, u.fonts.body, TEXT_2, &para, pad, y, inner);
            y += 24.0 * s;
        } else {
            y += 14.0 * s;
        }

        match u.page {
            Page::Welcome => {
                {
                    // A card of checks: "This PC" (two columns), or a single column of longer
                    // lines (problems, or what an update keeps).
                    // Rows are laid out first, so the card is drawn under them.
                    let cpad = 18.0 * s;
                    let row = 34.0 * s;
                    let badge_r = 9.0 * s;
                    let card_top = y;
                    let mut rows: Vec<(f32, f32, Mark, Text)> = Vec::new();
                    let mut cy = card_top + cpad - 4.0 * s;
                    if u.blocked || u.job.update_from.is_some() {
                        for (mark, line) in &u.checks {
                            let tw = inner - 2.0 * cpad - 30.0 * s;
                            let tx = pad + cpad + 30.0 * s;
                            let step = line_step(mem, u.fonts.body);
                            let mut lines = Vec::new();
                            let lh = block(&mut lines, mem, u.fonts.body, TEXT, line, tx, cy, tw).max(row - 8.0 * s);
                            let mut lines = lines.into_iter();
                            if let Some(first) = lines.next() {
                                rows.push((pad + cpad + badge_r, cy + step / 2.0, *mark, first));
                            }
                            texts.extend(lines);
                            cy += lh + 10.0 * s;
                        }
                    } else {
                        let col = (inner - 2.0 * cpad) / 2.0;
                        for (i, (mark, line)) in u.checks.iter().enumerate() {
                            let (cx, ry) = (pad + cpad + (i % 2) as f32 * col, cy + (i / 2) as f32 * row);
                            rows.push((
                                cx + badge_r,
                                ry + row / 2.0,
                                *mark,
                                Text {
                                    s: line.clone(),
                                    font: u.fonts.body,
                                    color: TEXT,
                                    rect: r(cx + 28.0 * s, ry, col - 34.0 * s, row),
                                    flags: DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                                },
                            ));
                        }
                        cy += u.checks.len().div_ceil(2) as f32 * row;
                    }
                    let card_h = cy - card_top + cpad - 4.0 * s;
                    cv.fill(rounded(pad, card_top, inner, card_h, 12.0 * s), CARD_EDGE);
                    cv.fill(rounded(pad + s, card_top + s, inner - 2.0 * s, card_h - 2.0 * s, 11.0 * s), CARD);
                    for (bx, by, mark, text) in rows {
                        cv.badge(bx, by, badge_r, mark);
                        texts.push(text);
                    }
                    y = card_top + card_h + 26.0 * s;
                }
                if u.needs_license && !u.blocked {
                    // Checkbox, label and link.
                    let bx = 20.0 * s;
                    let (_, lh) = measure(mem, u.fonts.body, "Ag", 200, true);
                    let row_h = (lh as f32).max(bx);
                    let box_y = y + (row_h - bx) / 2.0;
                    let label = "I accept the Android Software Development Kit License";
                    let (lw, _) = measure(mem, u.fonts.body, label, inner as i32, true);
                    let hot = u.hover == Some(Hit::Accept);
                    if u.accepted {
                        cv.fill(rounded(pad, box_y, bx, bx, 5.0 * s), if hot { ACCENT_HOVER } else { ACCENT });
                        cv.stroke(
                            polyline(&[(pad + 0.27 * bx, box_y + 0.52 * bx), (pad + 0.44 * bx, box_y + 0.69 * bx), (pad + 0.75 * bx, box_y + 0.33 * bx)]),
                            ON_DARK,
                            2.2,
                        );
                    } else {
                        cv.fill(rounded(pad, box_y, bx, bx, 5.0 * s), if hot { ACCENT } else { 0x94A3B8 });
                        cv.fill(rounded(pad + 1.6 * s, box_y + 1.6 * s, bx - 3.2 * s, bx - 3.2 * s, 3.8 * s), BG);
                    }
                    let lx = pad + bx + 10.0 * s;
                    texts.push(Text { s: label.into(), font: u.fonts.body, color: TEXT, rect: r(lx, y, lw as f32 + 2.0, row_h), flags: DT_SINGLELINE | DT_VCENTER });
                    hits.push((Hit::Accept, r(pad - 4.0 * s, y - 4.0 * s, bx + 10.0 * s + lw as f32 + 8.0 * s, row_h + 8.0 * s), true));
                    if u.show_focus && u.focus == Some(Hit::Accept) {
                        cv.stroke(rounded(pad - 3.0 * s, box_y - 3.0 * s, bx + 6.0 * s, bx + 6.0 * s, 7.0 * s), ACCENT, 1.5);
                    }
                    y += row_h + 10.0 * s;
                    // "Downloads … (about 2.6 GB) · Read the license", the link wrapping only if
                    // the line is too narrow.
                    let link = "Read the license";
                    let note = "Downloaded from Google, about 2.6 GB  ·  ";
                    let (nw, nh) = measure(mem, u.fonts.small, note, inner as i32, true);
                    let (kw, kh) = measure(mem, u.fonts.small_link, link, inner as i32, true);
                    texts.push(Text { s: note.into(), font: u.fonts.small, color: TEXT_3, rect: r(lx, y, nw as f32 + 2.0, nh as f32), flags: DT_SINGLELINE });
                    let (kx, ky) = if lx + (nw + kw) as f32 <= pad + inner { (lx + nw as f32, y) } else { (lx, y + nh as f32 + 2.0 * s) };
                    let link_hot = u.hover == Some(Hit::License);
                    texts.push(Text {
                        s: link.into(),
                        font: u.fonts.small_link,
                        color: if link_hot { ACCENT_HOVER } else { ACCENT },
                        rect: r(kx, ky, kw as f32 + 2.0, kh as f32),
                        flags: DT_SINGLELINE,
                    });
                    if link_hot || (u.show_focus && u.focus == Some(Hit::License)) {
                        cv.rect(kx, ky + kh as f32 - s, kw as f32, s.max(1.0), ACCENT);
                    }
                    hits.push((Hit::License, r(kx - 2.0 * s, ky - 2.0 * s, kw as f32 + 4.0 * s, kh as f32 + 4.0 * s), true));
                    y = ky + kh as f32;
                } else if u.job.install && !u.job.android && u.job.update_from.is_none() {
                    let note = "Android is already set up on this PC: your phone, its apps and data are kept.";
                    y += block(&mut texts, mem, u.fonts.small, TEXT_3, note, pad, y, inner);
                }
            }
            Page::Working => {
                let row = 42.0 * s;
                let rad = 11.0 * s;
                let t = u.started.elapsed().as_secs_f32();
                for step in &u.steps {
                    let (cx, cy) = (pad + rad, y + row / 2.0);
                    match step.state {
                        StepState::Done => cv.badge(cx, cy, rad, Mark::Ok),
                        StepState::Failed => cv.badge(cx, cy, rad, Mark::Bad),
                        StepState::Pending => {
                            cv.fill(circle(cx, cy, rad), PENDING);
                            cv.fill(circle(cx, cy, rad - 2.0 * s), BG);
                        }
                        StepState::Active => {
                            cv.fill(circle(cx, cy, rad), ACCENT_SOFT);
                            let a = t * 5.5;
                            cv.stroke(arc(cx, cy, rad - 1.5 * s, a, 4.2), ACCENT, 2.6);
                        }
                    }
                    let (font, col) = match step.state {
                        StepState::Active => (u.fonts.body_bold, TEXT),
                        StepState::Done => (u.fonts.body, TEXT),
                        StepState::Failed => (u.fonts.body_bold, BAD),
                        StepState::Pending => (u.fonts.body, TEXT_3),
                    };
                    texts.push(Text {
                        s: step.label.clone(),
                        font,
                        color: col,
                        rect: r(pad + 2.0 * rad + 14.0 * s, y, inner - 2.0 * rad - 14.0 * s, row),
                        flags: DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
                    });
                    y += row;
                }
                y += 14.0 * s;
                if let Some(err) = &u.error {
                    let epad = 16.0 * s;
                    let mut lines = Vec::new();
                    let eh = block(&mut lines, mem, u.fonts.body, 0x7F1D1D, err, pad + epad, y + epad, inner - 2.0 * epad);
                    cv.fill(rounded(pad, y, inner, eh + 2.0 * epad, 10.0 * s), BAD_EDGE);
                    cv.fill(rounded(pad + s, y + s, inner - 2.0 * s, eh + 2.0 * epad - 2.0 * s, 9.0 * s), BAD_SOFT);
                    texts.extend(lines);
                    y += eh + 2.0 * epad;
                } else if u.working || u.steps.iter().all(|s| s.state == StepState::Done) {
                    // Progress bar: determinate while downloading, a sweeping segment otherwise.
                    let bh = 8.0 * s;
                    cv.fill(rounded(pad, y, inner, bh, bh / 2.0), TRACK);
                    match u.progress {
                        Some(p) => {
                            let w = (inner * p.clamp(0.0, 1.0)).max(bh);
                            cv.fill(rounded(pad, y, w, bh, bh / 2.0), ACCENT);
                        }
                        None if u.working => {
                            let seg = inner * 0.28;
                            let phase = (t * 0.55).fract();
                            let x0 = pad - seg + (inner + seg) * phase;
                            let (a, b) = (x0.max(pad), (x0 + seg).min(pad + inner));
                            if b > a {
                                cv.fill(rounded(a, y, b - a, bh, bh / 2.0), ACCENT);
                            }
                        }
                        None => cv.fill(rounded(pad, y, inner, bh, bh / 2.0), ACCENT),
                    }
                    y += bh + 12.0 * s;
                    if !u.detail.is_empty() {
                        y += block(&mut texts, mem, u.fonts.small, TEXT_2, &u.detail, pad, y, inner);
                    }
                }
            }
            Page::Restart => {}
        }
        // Content must clear the footer; otherwise the window grows (after this paint).
        needed = (y + 18.0 * s - footer_top).ceil() as i32;

        // Footer: a note on the left, buttons on the right.
        let (primary, secondary, note): (Option<(&str, bool)>, &str, &str) = match u.page {
            Page::Welcome => {
                let label = match (&u.job.update_from, u.job.install) {
                    (Some(_), _) => "Update",
                    (None, true) => "Install",
                    (None, false) => "Set up",
                };
                let enabled = !u.blocked && (u.accepted || !u.needs_license);
                (Some((label, enabled)), if u.blocked { "Close" } else { "Cancel" }, "Just for you · no administrator rights needed")
            }
            Page::Working if u.error.is_some() => (Some(("Retry", true)), "Close", "Downloads resume where they stopped"),
            Page::Working if !u.working => (None, "Close", ""),
            Page::Working => (None, "Cancel", "You can keep using your PC meanwhile"),
            Page::Restart => (Some(("Restart now", true)), "Later", "Save your work in other apps first"),
        };
        let bh = 38.0 * s;
        let by = footer_top + (chf - footer_top - bh) / 2.0;
        let mut bx = cwf - pad;
        let mut button = |cv: &mut Canvas, texts: &mut Vec<Text>, hits: &mut Vec<(Hit, RECT, bool)>, hit: Hit, label: &str, enabled: bool, primary: bool| {
            let (lw, _) = measure(mem, u.fonts.button, label, 400, true);
            let w = (lw as f32 + 44.0 * s).max(if primary { 116.0 } else { 96.0 } * s);
            bx -= w;
            let (hot, down) = (u.hover == Some(hit) && enabled, u.pressed == Some(hit) && enabled);
            let rad = 8.0 * s;
            if primary {
                let fill = if !enabled {
                    DISABLED
                } else if down {
                    ACCENT_PRESSED
                } else if hot {
                    ACCENT_HOVER
                } else {
                    ACCENT
                };
                cv.fill(rounded(bx, by, w, bh, rad), fill);
            } else {
                cv.fill(rounded(bx, by, w, bh, rad), if hot { 0xA8B3C4 } else { 0xCBD5E1 });
                cv.fill(rounded(bx + s, by + s, w - 2.0 * s, bh - 2.0 * s, rad - s), if down { 0xE2E8F0 } else if hot { 0xF1F5F9 } else { BG });
            }
            if u.show_focus && u.focus == Some(hit) {
                cv.stroke(rounded(bx - 3.0 * s, by - 3.0 * s, w + 6.0 * s, bh + 6.0 * s, rad + 3.0 * s), ACCENT, 1.5);
            }
            texts.push(Text {
                s: label.into(),
                font: u.fonts.button,
                color: if primary { ON_DARK } else if enabled { TEXT } else { TEXT_3 },
                rect: r(bx, by, w, bh),
                flags: DT_SINGLELINE | DT_CENTER | DT_VCENTER,
            });
            hits.push((hit, r(bx, by, w, bh), enabled));
            bx -= 10.0 * s;
        };
        if let Some((label, enabled)) = primary {
            button(&mut cv, &mut texts, &mut hits, Hit::Primary, label, enabled, true);
        }
        button(&mut cv, &mut texts, &mut hits, Hit::Secondary, secondary, true, false);
        if !note.is_empty() {
            texts.push(Text {
                s: note.into(),
                font: u.fonts.small,
                color: TEXT_3,
                rect: r(pad, footer_top, (bx - pad - 8.0 * s).max(0.0), chf - footer_top),
                flags: DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            });
        }

        // Shapes -> a DIB, text on top with ClearType, then one copy to the window.
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cw,
                biHeight: -ch,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        if let Ok(dib) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !bits.is_null() {
                let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (cw * ch * 4) as usize);
                for (d, p) in dst.chunks_exact_mut(4).zip(cv.pm.data().chunks_exact(4)) {
                    d[0] = p[2];
                    d[1] = p[1];
                    d[2] = p[0];
                    d[3] = 255;
                }
            }
            let old = SelectObject(mem, dib.into());
            SetBkMode(mem, TRANSPARENT);
            for t in &texts {
                let o = SelectObject(mem, t.font.into());
                SetTextColor(mem, cref(t.color));
                let mut buf: Vec<u16> = t.s.encode_utf16().collect();
                let mut rc = t.rect;
                DrawTextW(mem, &mut buf, &mut rc, t.flags | DT_NOPREFIX | DT_LEFT);
                SelectObject(mem, o);
            }
            let _ = BitBlt(hdc, 0, 0, cw, ch, Some(mem), 0, 0, SRCCOPY);
            SelectObject(mem, old);
            let _ = DeleteObject(dib.into());
        }
        let _ = DeleteDC(mem);
    }
    u.hits = hits;
    needed
}

fn hit_at(x: i32, y: i32) -> Option<Hit> {
    with(|u| u.hits.iter().find(|(_, rc, _)| x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom).map(|(h, _, _)| *h)).flatten()
}

fn hit_enabled(hit: Hit) -> bool {
    with(|u| u.hits.iter().any(|(h, _, e)| *h == hit && *e)).unwrap_or(false)
}

/// Tab order: checkbox, link, secondary, primary (enabled ones).
fn move_focus(back: bool) {
    with(|u| {
        let order = [Hit::Accept, Hit::License, Hit::Secondary, Hit::Primary];
        let avail: Vec<Hit> = order.iter().copied().filter(|h| u.hits.iter().any(|(x, _, e)| x == h && *e)).collect();
        if avail.is_empty() {
            return;
        }
        let i = u.focus.and_then(|f| avail.iter().position(|h| *h == f));
        let n = avail.len();
        let next = match (i, back) {
            (None, false) => 0,
            (None, true) => n - 1,
            (Some(i), false) => (i + 1) % n,
            (Some(i), true) => (i + n - 1) % n,
        };
        u.focus = Some(avail[next]);
        u.show_focus = true;
    });
    redraw();
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let pt = || ((lp.0 & 0xffff) as u16 as i16 as i32, ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32);
        match msg {
            WM_APP_JOB => {
                loop {
                    let job = JOBS.lock().unwrap().pop_front();
                    match job {
                        Some(j) => j(),
                        None => break,
                    }
                }
                LRESULT(0)
            }
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER if wp.0 == ANIM_TIMER => {
                redraw();
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = pt();
                let hit = hit_at(x, y);
                let changed = with(|u| {
                    let c = u.hover != hit;
                    u.hover = hit;
                    c
                })
                .unwrap_or(false);
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                if changed {
                    redraw();
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with(|u| u.hover = None);
                redraw();
                LRESULT(0)
            }
            WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                let hot = with(|u| u.hover.is_some_and(|h| u.hits.iter().any(|(x, _, e)| *x == h && *e))).unwrap_or(false);
                let cursor = LoadCursorW(None, if hot { IDC_HAND } else { IDC_ARROW }).unwrap_or_default();
                SetCursor(Some(cursor));
                LRESULT(1)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = pt();
                let hit = hit_at(x, y).filter(|h| hit_enabled(*h));
                with(|u| {
                    u.pressed = hit;
                    u.show_focus = false;
                });
                if hit.is_some() {
                    SetCapture(hwnd);
                }
                redraw();
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = pt();
                let pressed = with(|u| u.pressed.take()).flatten();
                let _ = ReleaseCapture();
                redraw();
                if let Some(h) = pressed {
                    if hit_at(x, y) == Some(h) {
                        activate(h);
                    }
                }
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wp.0 as u16;
                if vk == VK_TAB.0 {
                    move_focus(GetKeyState(VK_SHIFT.0 as i32) < 0);
                } else if vk == VK_RETURN.0 {
                    let focused = with(|u| u.focus.filter(|_| u.show_focus)).flatten();
                    activate(focused.unwrap_or(Hit::Primary));
                } else if vk == VK_SPACE.0 {
                    let focused = with(|u| u.focus.filter(|_| u.show_focus)).flatten();
                    if let Some(h) = focused {
                        activate(h);
                    } else if with(|u| u.needs_license && u.page == Page::Welcome).unwrap_or(false) {
                        activate(Hit::Accept);
                    }
                } else if vk == VK_ESCAPE.0 {
                    activate(Hit::Secondary);
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let dpi = (wp.0 & 0xffff) as u32;
                with(|u| {
                    u.dpi = dpi;
                    u.fonts = Fonts::new(dpi);
                    u.icon = icon_pixmap((52.0 * dpi as f32 / 96.0).round() as u32);
                });
                let rc = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, SWP_NOZORDER | SWP_NOACTIVATE);
                redraw();
                LRESULT(0)
            }
            WM_GETDPISCALEDSIZE => LRESULT(0),
            WM_CLOSE => {
                activate_close();
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), ANIM_TIMER);
                UI.with(|u| u.borrow_mut().take());
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// The window's close button: like Cancel (asks first while working).
fn activate_close() {
    let restart = with(|u| u.page == Page::Restart).unwrap_or(false);
    if restart { close() } else { cancel() }
}
