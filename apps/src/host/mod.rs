//! The broker (Droidport.exe): owns the Android VM, the display slots, every app window and
//! the task router. One per user; started on demand, hibernates the VM and exits when idle.

pub mod frames;
pub mod clipboard;
pub mod gesture;
pub mod manager;
pub mod phone;
pub mod render;
pub mod router;
pub mod settings;
pub mod setup_ui;
pub mod slots;
pub mod ui;
pub mod vm;
pub mod window;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use crate::ipc::{self, Reply, Request};
use crate::pb::ctl::InputEvent;
use crate::state::{AppEntry, State};
use crate::{apk, info, paths, pkg, shell, warn};
use frames::FrameShared;
use router::WmEvent;
use slots::{SLOTS, SlotCfg};
use ui::SendHwnd;

pub enum UiEvent {
    Resized { pkg: String, w: u32, h: u32, dpi: u32 },
    Focus { pkg: String, active: bool },
    Touched { pkg: String },
    Closed { pkg: String },
    /// Re-home a window onto a freshly (re)started VM.
    Reattach { pkg: String },
    /// The Android apps manager window was closed.
    ManagerClosed,
    /// The phone's power button (or its menu, or a click on its "off" screen).
    PhonePower { on: bool },
    /// Back / Home / Recents on the phone (Android key code).
    PhoneKey { code: i32 },
    /// Turn the phone: Android display rotation in quarter turns (0 portrait, 1 landscape).
    PhoneRotate { turns: u8 },
    /// Open the app drawer; `w`x`h` is the phone's screen as currently shown.
    PhoneAllApps { w: u32, h: u32 },
    /// Open Android Settings on the phone.
    PhoneSettings,
    /// The phone's screen is shown `zoom` times larger than at its default size (after a resize,
    /// maximize or turn): Android's density follows so icons and text keep their size.
    PhoneZoom { zoom: f32 },
    /// Mouse wheel over a window: `v` notches up and `h` notches right at (`x`, `y`) on the
    /// phone (`pkg` = None) or an app's display, in the display's own (rotated) coordinates.
    Scroll { pkg: Option<String>, x: i32, y: i32, v: f32, h: f32 },
    /// Text copied on Windows, for Android's clipboard.
    ClipboardToAndroid { text: String },
    /// "Share the clipboard with Windows" was switched.
    ShareClipboard { on: bool },
    PhoneFocus { active: bool },
    PhoneClosed,
    /// App packages dropped on the phone or picked from its menu.
    PhoneInstall { files: Vec<PathBuf> },
    /// "Phone settings" were applied.
    ApplySettings { memory_mb: u32, cores: u32, data_gb: u32, camera_mic: bool },
    /// Android's storage was just reset: put back the apps installed from files.
    ReinstallAfterReset,
}

/// Focus-tracking key for the phone window (no package name can contain this character).
const PHONE_KEY: &str = "\u{1}phone";

static UI_TX: OnceLock<UnboundedSender<UiEvent>> = OnceLock::new();
static RT: OnceLock<tokio::runtime::Handle> = OnceLock::new();
static BROKER: OnceLock<Arc<Broker>> = OnceLock::new();
/// Windows is shutting down, restarting or signing out: save Android, start nothing new.
static SESSION_ENDING: AtomicBool = AtomicBool::new(false);
/// Set once the save started for the ending session has finished.
static SESSION_SAVED: std::sync::Mutex<Option<Arc<AtomicBool>>> = std::sync::Mutex::new(None);

pub fn ui_event(e: UiEvent) {
    if let Some(tx) = UI_TX.get() {
        let _ = tx.send(e);
    }
}

pub fn spawn(f: impl Future<Output = ()> + Send + 'static) {
    if let Some(h) = RT.get() {
        h.spawn(f);
    }
}

struct WinRec {
    hwnd: SendHwnd,
    slot: Option<u32>,
    display: i32,
    frames: Arc<FrameShared>,
    pump: Option<JoinHandle<()>>,
    _input_tx: UnboundedSender<InputEvent>,
    input_rx: Option<UnboundedReceiver<InputEvent>>,
    forwarder: Option<JoinHandle<()>>,
    last_focus: Instant,
    client: (u32, u32, u32),
    component: Option<String>,
    /// Slot was taken by another window (LRU); focusing this window resumes it.
    paused: bool,
    /// An attach is in flight (focus, launch and router can all ask for one).
    attaching: bool,
    /// Last time we (re)started the app on its display; newer than a task removal means the
    /// app was relaunched, not exited.
    started_at: Instant,
}

#[derive(Debug, Clone)]
struct TaskRec {
    root: i32,
    display: i32,
    pkg: Option<String>,
}

#[derive(Default)]
struct Inner {
    slots: [Option<SlotCfg>; SLOTS],
    owners: [Option<String>; SLOTS],
    windows: HashMap<String, WinRec>,
    tasks: HashMap<i32, TaskRec>,
    suppress: HashMap<String, Instant>,
    /// Tasks the router just moved; their follow-up events must not trigger another move.
    moving: HashMap<i32, Instant>,
    focus_display: i32,
}

impl Inner {
    fn suppressed(&self, pkg: &str) -> bool {
        self.suppress.get(pkg).is_some_and(|t| Instant::now() < *t)
    }
}

pub struct Broker {
    state: std::sync::Mutex<State>,
    runtime: tokio::sync::Mutex<Option<vm::Runtime>>,
    inner: tokio::sync::Mutex<Inner>,
    busy: AtomicUsize,
    idle_since: std::sync::Mutex<Option<Instant>>,
    active: std::sync::Mutex<Option<String>>,
    eco: AtomicBool,
    wm_tx: UnboundedSender<WmEvent>,
    /// Serializes manager operations (refresh, installs, uninstalls).
    op: tokio::sync::Mutex<()>,
    /// Serializes hibernation: two concurrent saves would see the VM mid-save and kill it.
    power: tokio::sync::Mutex<()>,
    /// Android's package list from the last refresh.
    live: std::sync::Mutex<Option<Live>>,
    phone: tokio::sync::Mutex<PhoneRec>,
    /// The phone window is open (read by the router and the idle timer without locking).
    phone_open: AtomicBool,
    /// The user turned the phone on: it stays on (no idle hibernation) until they turn it off,
    /// and Windows sign-in turns it back on.
    phone_kept_on: AtomicBool,
    /// Android's main-display rotation as last seen (quarter turns).
    phone_turns: std::sync::atomic::AtomicU8,
    /// Mouse wheel input not yet sent, per Android display (sends are coalesced while one runs).
    scrolls: std::sync::Mutex<HashMap<i32, ScrollAcc>>,
    /// Serializes Display 0 configuration (attach orientation sync, rotations, and density changes)
    /// so overlapping `wm` transitions cannot race or wedge Android's WindowManager.
    display_cfg: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct ScrollAcc {
    x: i32,
    y: i32,
    v: f32,
    h: f32,
    sending: bool,
}

/// Android density for the phone's screen shown `zoom` times its default size: icons and text
/// keep their default size, and the extra room shows more (like a tablet), in steps of 8 dpi.
fn phone_density(physical: u32, zoom: f32) -> u32 {
    if !(zoom > 1.03) {
        return physical;
    }
    let dpi = ((physical as f32 / zoom / 8.0).round() as u32 * 8).max(120);
    dpi.min(physical)
}

/// `wm density` output -> (physical, override).
fn parse_density(out: &str) -> (Option<u32>, Option<u32>) {
    let get = |label: &str| {
        out.lines().find_map(|l| l.trim().strip_prefix(label).and_then(|v| v.trim().parse::<u32>().ok()))
    };
    (get("Physical density:"), get("Override density:"))
}

/// Extracts Display 0's current rotation (`0..=3`) from `dumpsys window displays` output,
/// scoped to `Display: mDisplayId=0` so secondary app displays cannot rotate the phone window.
fn parse_display0_rotation(out: &str) -> Option<u8> {
    fn parse_token(val: &str) -> Option<u8> {
        match val {
            "0" | "ROTATION_0" => Some(0),
            "1" | "ROTATION_90" => Some(1),
            "2" | "ROTATION_180" => Some(2),
            "3" | "ROTATION_270" => Some(3),
            _ => None,
        }
    }
    fn line_rotation(line: &str) -> Option<u8> {
        for tok in line.split_whitespace() {
            if let Some(rest) = tok.strip_prefix("mRotation=") {
                let val = rest.trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                if let Some(r) = parse_token(val) {
                    return Some(r);
                }
            }
        }
        None
    }

    let mut saw_display_header = false;
    let mut in_display0 = false;
    for line in out.lines() {
        if let Some(pos) = line.find("Display: mDisplayId=") {
            let id_str: String = line[pos + "Display: mDisplayId=".len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(id) = id_str.parse::<u32>() {
                saw_display_header = true;
                if in_display0 && id != 0 {
                    break;
                }
                in_display0 = id == 0;
            }
        }
        if in_display0 {
            if let Some(r) = line_rotation(line) {
                return Some(r);
            }
        }
    }
    if !saw_display_header {
        for line in out.lines() {
            if let Some(r) = line_rotation(line) {
                return Some(r);
            }
        }
    }
    None
}

async fn read_display0_rotation(adb: &crate::adb::Adb) -> Option<u8> {
    let out = tokio::time::timeout(
        Duration::from_secs(4),
        adb.sh("dumpsys window displays | grep -E 'Display: mDisplayId=|mRotation='"),
    )
    .await
    .ok()?
    .ok()?;
    parse_display0_rotation(&out)
}

/// Locks Display 0 to `want` (disabling sensor auto-rotation) and waits briefly for WindowManager
/// to commit the new orientation. Returns the actual rotation observed.
async fn apply_display0_rotation(adb: &crate::adb::Adb, want: u8) -> u8 {
    let want = want % 4;
    let cur = read_display0_rotation(adb).await;
    let cmd = format!(
        "settings put system accelerometer_rotation 0; wm set-ignore-orientation-request true; wm fixed-to-user-rotation -d 0 enabled; wm user-rotation -d 0 lock {want}"
    );
    match tokio::time::timeout(Duration::from_secs(6), adb.sh(&cmd)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            warn!("rotating the phone: {e:#}");
            return cur.unwrap_or(0);
        }
        Err(_) => {
            warn!("rotating the phone: timed out");
            return cur.unwrap_or(0);
        }
    }
    if cur == Some(want) {
        return want;
    }
    let deadline = Instant::now() + Duration::from_millis(1600);
    let mut actual = cur;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Some(r) = read_display0_rotation(adb).await {
            actual = Some(r);
            if r == want {
                // Give SurfaceFlinger a vsync window to finish composing the rotated frame.
                tokio::time::sleep(Duration::from_millis(120)).await;
                return r;
            }
        }
    }
    actual.unwrap_or(want)
}

/// The phone window and the frame stream of Android's main display feeding it.
#[derive(Default)]
struct PhoneRec {
    hwnd: Option<SendHwnd>,
    frames: Option<Arc<FrameShared>>,
    /// Frame pump and the VM process it streams from.
    pump: Option<(u32, JoinHandle<()>)>,
}

fn display_cfg(client: (u32, u32, u32), ui_scale: f32) -> SlotCfg {
    let (w, h, dpi) = client;
    slots::clamp(w, h, (160.0 * dpi.max(96) as f32 / 96.0 * ui_scale).round() as u32)
}

/// Work in progress (a request or a manager operation): the idle countdown waits for it and
/// restarts when it ends.
struct Busy<'a>(&'a Broker);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
        if let Some(t) = self.0.idle_since.lock().unwrap().as_mut() {
            *t = Instant::now();
        }
    }
}

/// Keeps the file an app was installed from (a hard link when possible, so it costs no space
/// while the original exists) so the app can be restored if Android ever loses it.
fn keep_installer(pkg: &str, src: &std::path::Path) -> Result<()> {
    let dir = paths::installers_dir().join(pkg);
    if std::fs::canonicalize(&dir).is_ok_and(|d| src.starts_with(d)) {
        return Ok(()); // restoring from the kept copy itself
    }
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(src.file_name().context("installer has no file name")?);
    if std::fs::hard_link(src, &dest).is_err() {
        std::fs::copy(src, &dest)?;
    }
    Ok(())
}

fn kept_installer(pkg: &str) -> Option<PathBuf> {
    std::fs::read_dir(paths::installers_dir().join(pkg)).ok()?.flatten().map(|e| e.path()).find(|p| p.is_file())
}

impl Broker {
    fn new(wm_tx: UnboundedSender<WmEvent>) -> Self {
        Broker {
            state: std::sync::Mutex::new(State::load()),
            runtime: tokio::sync::Mutex::new(None),
            inner: tokio::sync::Mutex::new(Inner::default()),
            busy: AtomicUsize::new(0),
            idle_since: std::sync::Mutex::new(Some(Instant::now())),
            active: std::sync::Mutex::new(None),
            eco: AtomicBool::new(false),
            wm_tx,
            op: tokio::sync::Mutex::new(()),
            power: tokio::sync::Mutex::new(()),
            live: std::sync::Mutex::new(None),
            phone: tokio::sync::Mutex::new(PhoneRec::default()),
            phone_open: AtomicBool::new(false),
            phone_kept_on: AtomicBool::new(false),
            phone_turns: std::sync::atomic::AtomicU8::new(0),
            scrolls: std::sync::Mutex::new(HashMap::new()),
            display_cfg: tokio::sync::Mutex::new(()),
        }
    }

    fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn mark_busy(&self) -> Busy<'_> {
        self.busy.fetch_add(1, Ordering::SeqCst);
        Busy(self)
    }

    fn update_state(&self, f: impl FnOnce(&mut State)) {
        let mut s = self.state.lock().unwrap();
        f(&mut s);
        if let Err(e) = s.save() {
            warn!("saving state: {e:#}");
        }
    }

    /// The running VM, booting it (and re-attaching existing windows) when needed.
    async fn runtime(self: &Arc<Self>, reply: &Reply) -> Result<vm::Runtime> {
        if SESSION_ENDING.load(Ordering::SeqCst) {
            bail!("Windows is shutting down");
        }
        let mut guard = self.runtime.lock().await;
        if let Some(rt) = guard.as_ref() {
            if rt.adb.is_alive() && crate::win::process_alive(rt.vm.disc.pid) {
                return Ok(rt.clone());
            }
            warn!("VM connection lost; reconnecting");
        }
        let state = self.state();
        let r2 = reply.clone();
        let rt = vm::ensure(&state, move |m| r2.progress(m, None)).await?;
        *guard = Some(rt.clone());
        drop(guard);
        if state.wipe_pending && rt.fresh {
            // The start that just finished reset Android's storage. (Routed through the event
            // loop: spawning it here would make the runtime() future recursive.)
            self.update_state(|s| {
                s.wipe_pending = false;
                s.learned.clear();
            });
            ui_event(UiEvent::ReinstallAfterReset);
        }
        self.on_new_runtime(&rt).await;
        Ok(rt)
    }

    async fn on_new_runtime(self: &Arc<Self>, rt: &vm::Runtime) {
        // Seed the task map, start the router, and re-home any windows from a previous VM.
        let seed = rt.adb.sh("am stack list").await.unwrap_or_default();
        let reattach: Vec<String> = {
            let mut inner = self.inner.lock().await;
            inner.tasks.clear();
            for (task, root, display, pkg) in router::parse_stack_list(&seed) {
                inner.tasks.insert(task, TaskRec { root, display, pkg: Some(pkg) });
            }
            inner.slots = Default::default();
            inner.owners = Default::default();
            for w in inner.windows.values_mut() {
                w.slot = None;
                w.display = -1;
                if let Some(p) = w.pump.take() {
                    p.abort();
                }
            }
            inner.windows.keys().cloned().collect()
        };
        tokio::spawn(router::run(rt.adb.clone(), self.wm_tx.clone()));
        tokio::spawn(clipboard_pump(self.clone(), rt.clone()));
        // Routed through the UI event loop: calling attach_display from here would make the
        // runtime() future recursive.
        for pkg in reattach {
            ui_event(UiEvent::Reattach { pkg });
        }
        self.phone_attach().await;
    }

    fn entry_for(&self, pkg: &str) -> AppEntry {
        let st = self.state();
        st.apps.get(pkg).or_else(|| st.learned.get(pkg)).cloned().unwrap_or_else(|| AppEntry {
            package: pkg.to_string(),
            label: pkg.rsplit('.').next().unwrap_or(pkg).to_string(),
            version: String::new(),
            component: None,
            orientation: Default::default(),
            icon: None,
            size_bytes: 0,
        })
    }

    /// Learns label/icon for apps installed inside Android (Play Store etc.). Results are kept
    /// in `state.learned` so the (possibly 100+ MB) base APK is pulled and parsed only once.
    async fn learn_app(self: &Arc<Self>, rt: &vm::Runtime, pkg: &str, integrate: bool) -> Result<AppEntry> {
        if let Some(e) = self.state().apps.get(pkg) {
            return Ok(e.clone());
        }
        let cached = self.state().learned.get(pkg).cloned();
        let entry = match cached {
            Some(e) => e,
            None => {
                let tmp = paths::cache_dir().join(format!("pull-{pkg}.apk"));
                pkg::pull_base_apk(&rt.adb, pkg, &tmp).await?;
                let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
                let tmp2 = tmp.clone();
                let inspected = tokio::task::spawn_blocking(move || apk::inspect(&tmp2, true)).await?;
                let _ = std::fs::remove_file(&tmp);
                let (info, icon) = inspected?;
                let icon_path = icon.as_ref().and_then(|i| shell::save_icon(pkg, i).ok());
                let label = match pkg {
                    "com.android.settings" => "Android Settings".to_string(),
                    _ => info.label.clone(),
                };
                let e = AppEntry {
                    package: pkg.to_string(),
                    label,
                    version: info.version_name.clone(),
                    component: info.launcher.as_ref().map(|a| format!("{pkg}/{a}")),
                    orientation: info.orientation,
                    icon: icon_path,
                    size_bytes: size,
                };
                let e2 = e.clone();
                self.update_state(move |s| {
                    s.learned.insert(e2.package.clone(), e2);
                });
                e
            }
        };
        if integrate {
            shell::integrate(&entry)?;
            let e2 = entry.clone();
            self.update_state(move |s| {
                s.learned.remove(&e2.package);
                s.apps.insert(e2.package.clone(), e2);
            });
        }
        Ok(entry)
    }

    async fn launch(self: &Arc<Self>, pkg: &str, reply: &Reply) -> Result<()> {
        let t0 = Instant::now();
        let existing = {
            let mut inner = self.inner.lock().await;
            inner.windows.get_mut(pkg).map(|w| {
                w.started_at = Instant::now();
                (w.hwnd, w.component.clone(), w.display, w.slot.is_some())
            })
        };
        if let Some((h, component, display, attached)) = existing {
            ui::post(move || window::focus(h));
            // Like tapping a launcher icon: brings the task back, or restarts an app that exited.
            match (attached, component) {
                (true, Some(c)) => {
                    let rt = self.runtime(reply).await?;
                    pkg::start_on_display(&rt.adb, &c, display).await?;
                }
                _ => self.attach_display(pkg).await?,
            }
            return Ok(());
        }
        let entry = self.entry_for(pkg);
        let hwnd = self.open_window(&entry).await?;
        crate::debug!("launch {pkg}: window after {:?}", t0.elapsed());
        let label = entry.label.clone();
        if self.runtime.lock().await.is_none() {
            ui::post(move || window::set_title(hwnd, &format!("{label} — starting Android…")));
        }
        let res = async {
            let rt = self.runtime(reply).await?;
            crate::debug!("launch {pkg}: runtime after {:?}", t0.elapsed());
            // Apps Droidport installed are known; only probe Android for unknown packages.
            let mut shown = entry.clone();
            if !self.state().apps.contains_key(pkg) && !self.state().learned.contains_key(pkg) {
                if !pkg::is_installed(&rt.adb, pkg).await? {
                    bail!("{pkg} is not installed in Android");
                }
                // Learning label/icon means pulling the whole base APK; do it in the background
                // so the app starts now and the window picks up its identity when ready.
                let (me, rt2, p) = (self.clone(), rt.clone(), pkg.to_string());
                tokio::spawn(async move {
                    match me.learn_app(&rt2, &p, false).await {
                        Ok(e) => ui::post(move || window::set_identity(hwnd, &e)),
                        Err(err) => warn!("learning {p}: {err:#}"),
                    }
                });
            } else if let Some(e) = self.state().learned.get(pkg) {
                shown = e.clone();
            }
            crate::debug!("launch {pkg}: checked after {:?}", t0.elapsed());
            let s2 = shown.clone();
            ui::post(move || window::set_identity(hwnd, &s2));
            match self.attach_display(pkg).await {
                Err(e) if self.state().apps.contains_key(pkg) => {
                    // Android can lose an app Droidport installed (a full boot after a crash or
                    // an unclean shutdown); reinstall it from the kept installer and retry once.
                    let Some(kept) = kept_installer(pkg) else { return Err(e) };
                    if pkg::is_installed(&rt.adb, pkg).await.unwrap_or(true) {
                        return Err(e);
                    }
                    warn!("{pkg} is missing from Android; restoring it from {}", kept.display());
                    let title = format!("{} — restoring…", entry.label);
                    ui::post(move || window::set_title(hwnd, &title));
                    Box::pin(self.install(kept, false, reply)).await.context("restoring the app")?;
                    ui::post(move || window::set_identity(hwnd, &shown));
                    self.attach_display(pkg).await
                }
                r => r,
            }
        }
        .await;
        if let Err(e) = res {
            self.close_window(pkg, true).await;
            return Err(e);
        }
        Ok(())
    }

    async fn open_window(self: &Arc<Self>, entry: &AppEntry) -> Result<SendHwnd> {
        let frames = FrameShared::new()?;
        let (tx, rx) = unbounded_channel();
        let (e2, f2, t2) = (entry.clone(), frames.clone(), tx.clone());
        let scale = self.state().settings.ui_scale;
        let created = ui::call(move || window::create(&e2, f2, t2, scale)).await??;
        let mut inner = self.inner.lock().await;
        inner.windows.insert(
            entry.package.clone(),
            WinRec {
                hwnd: created.hwnd,
                slot: None,
                display: -1,
                frames,
                pump: None,
                _input_tx: tx,
                input_rx: Some(rx),
                forwarder: None,
                last_focus: Instant::now(),
                client: (created.w, created.h, created.dpi),
                component: entry.component.clone(),
                paused: false,
                attaching: false,
                started_at: Instant::now(),
            },
        );
        *self.idle_since.lock().unwrap() = None;
        self.update_tray(&inner);
        Ok(created.hwnd)
    }

    fn update_tray(&self, inner: &Inner) {
        let n = inner.windows.len();
        let tip = if n == 0 { "Droidport — Android idle".to_string() } else { format!("Droidport — {n} Android app window(s)") };
        ui::post(move || ui::tray_tip(&tip));
    }

    /// Gives `pkg`'s window an emulator display slot, starts the app on it, and starts frames
    /// and input. Evicts the least-recently-used window when all slots are busy. Idempotent:
    /// concurrent requests for the same window collapse into one.
    async fn attach_display(self: &Arc<Self>, pkg: &str) -> Result<()> {
        {
            let mut inner = self.inner.lock().await;
            let w = inner.windows.get_mut(pkg).context("window closed")?;
            if w.attaching {
                return Ok(());
            }
            w.attaching = true;
        }
        let r = self.attach_display_inner(pkg).await;
        if let Some(w) = self.inner.lock().await.windows.get_mut(pkg) {
            w.attaching = false;
            if r.is_ok() {
                w.paused = false;
            }
        }
        r
    }

    async fn attach_display_inner(self: &Arc<Self>, pkg: &str) -> Result<()> {
        let rt = self.runtime(&Reply::sink()).await?;
        let ui_scale = self.state().settings.ui_scale;
        let (slot, cfg, evicted) = {
            let mut inner = self.inner.lock().await;
            let (client, own_slot) = {
                let w = inner.windows.get(pkg).context("window closed")?;
                (w.client, w.slot)
            };
            let cfg = display_cfg(client, ui_scale);
            let mut evicted = None;
            let slot = match own_slot.map(|s| (s - 1) as usize).or_else(|| inner.owners.iter().position(Option::is_none)) {
                Some(i) => i,
                None => {
                    let victim = inner
                        .windows
                        .iter()
                        .filter(|(p, w)| p.as_str() != pkg && w.slot.is_some())
                        .min_by_key(|(_, w)| w.last_focus)
                        .map(|(p, _)| p.clone())
                        .context("no display slot available")?;
                    let w = inner.windows.get_mut(&victim).unwrap();
                    let i = (w.slot.take().unwrap() - 1) as usize;
                    w.display = -1;
                    w.paused = true;
                    if let Some(p) = w.pump.take() {
                        p.abort();
                    }
                    let h = w.hwnd;
                    inner.suppress.insert(victim.clone(), Instant::now() + Duration::from_secs(4));
                    evicted = Some((victim, h));
                    i
                }
            };
            inner.owners[slot] = Some(pkg.to_string());
            inner.slots[slot] = Some(cfg);
            inner.windows.get_mut(pkg).context("window closed")?.slot = Some(slot as u32 + 1);
            inner.suppress.insert(pkg.to_string(), Instant::now() + Duration::from_secs(3));
            slots::apply(&rt.vm.grpc.ctl, &inner.slots).await?;
            (slot as u32 + 1, cfg, evicted)
        };
        if let Some((victim, h)) = evicted {
            let label = self.entry_for(&victim).label;
            ui::post(move || {
                window::set_display(h, 0, 0, 0);
                window::set_title(h, &format!("{label} — paused (click to resume)"));
            });
        }
        let display = slots::android_display_id(&rt.adb, slot).await?;
        let component = {
            let inner = self.inner.lock().await;
            inner.windows.get(pkg).and_then(|w| w.component.clone())
        };
        let component = match component {
            Some(c) => c,
            None => pkg::resolve_launcher(&rt.adb, pkg).await?.with_context(|| format!("{pkg} has no launcher activity"))?,
        };
        {
            let mut inner = self.inner.lock().await;
            let w = inner.windows.get_mut(pkg).context("window closed")?;
            w.slot = Some(slot);
            w.display = display;
            w.component = Some(component.clone());
            w.started_at = Instant::now();
            if let Some(p) = w.pump.take() {
                p.abort();
            }
            w.pump = Some(frames::spawn_pump(rt.vm.grpc.ctl.clone(), slot, cfg.w, cfg.h, w.frames.clone()));
            if w.forwarder.is_none() {
                if let Some(rx) = w.input_rx.take() {
                    w.forwarder = Some(tokio::spawn(forward_input(self.clone(), rx)));
                }
            }
            let h = w.hwnd;
            inner.focus_display = display;
            ui::post(move || window::set_display(h, slot, cfg.w, cfg.h));
        }
        pkg::start_on_display(&rt.adb, &component, display).await?;
        info!("{pkg} on slot {slot} (display {display}) {}x{}@{}", cfg.w, cfg.h, cfg.dpi);
        Ok(())
    }

    async fn on_resize(self: &Arc<Self>, pkg: String, w: u32, h: u32, dpi: u32) {
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        let ui_scale = self.state().settings.ui_scale;
        let mut inner = self.inner.lock().await;
        let Some(win) = inner.windows.get_mut(&pkg) else { return };
        win.client = (w, h, dpi);
        let Some(slot) = win.slot else { return };
        let cfg = display_cfg((w, h, dpi), ui_scale);
        let i = (slot - 1) as usize;
        if inner.slots[i] == Some(cfg) {
            return;
        }
        inner.slots[i] = Some(cfg);
        if let Err(e) = slots::apply(&rt.vm.grpc.ctl, &inner.slots).await {
            warn!("resize {pkg}: {e:#}");
            return;
        }
        let win = inner.windows.get_mut(&pkg).unwrap();
        if let Some(p) = win.pump.take() {
            p.abort();
        }
        win.pump = Some(frames::spawn_pump(rt.vm.grpc.ctl.clone(), slot, cfg.w, cfg.h, win.frames.clone()));
        let hwnd = win.hwnd;
        ui::post(move || window::set_display(hwnd, slot, cfg.w, cfg.h));
    }

    async fn close_window(self: &Arc<Self>, pkg: &str, destroy: bool) {
        let rt = self.runtime.lock().await.clone();
        let mut inner = self.inner.lock().await;
        let Some(mut w) = inner.windows.remove(pkg) else { return };
        // Removing the display moves the task to the hidden default display; don't route it back.
        inner.suppress.insert(pkg.to_string(), Instant::now() + Duration::from_secs(4));
        if let Some(p) = w.pump.take() {
            p.abort();
        }
        if let Some(f) = w.forwarder.take() {
            f.abort();
        }
        if let Some(slot) = w.slot {
            let i = (slot - 1) as usize;
            inner.slots[i] = None;
            inner.owners[i] = None;
            if let Some(rt) = &rt {
                if let Err(e) = slots::apply(&rt.vm.grpc.ctl, &inner.slots).await {
                    warn!("releasing slot {slot}: {e:#}");
                }
            }
        }
        if destroy {
            let h = w.hwnd;
            ui::post(move || window::destroy(h));
        }
        if inner.windows.is_empty() {
            *self.idle_since.lock().unwrap() = Some(Instant::now());
        }
        self.update_tray(&inner);
    }

    fn set_eco(&self, eco: bool) {
        if !self.state().settings.eco_when_unfocused && eco {
            return;
        }
        if self.eco.swap(eco, Ordering::SeqCst) == eco {
            return;
        }
        if let Ok(g) = self.runtime.try_lock() {
            if let Some(rt) = g.as_ref() {
                crate::win::set_eco_qos(rt.vm.disc.pid, eco);
            }
        }
    }

    /// Frames delivered to every Android window so far (app windows and the phone).
    async fn frames_shown(&self) -> u64 {
        let apps: u64 = self.inner.lock().await.windows.values().map(|w| w.frames.count.load(Ordering::Relaxed)).sum();
        let phone = self.phone.lock().await.frames.as_ref().map(|f| f.count.load(Ordering::Relaxed)).unwrap_or(0);
        apps + phone
    }

    async fn on_focus(self: &Arc<Self>, pkg: String, active: bool) {
        if active {
            *self.active.lock().unwrap() = Some(pkg.clone());
            self.set_eco(false);
            let (needs_slot, refocus) = {
                let mut inner = self.inner.lock().await;
                let focus_display = inner.focus_display;
                let Some(w) = inner.windows.get_mut(&pkg) else { return };
                w.last_focus = Instant::now();
                let refocus = w.slot.is_some() && w.display != focus_display;
                if refocus {
                    w.started_at = Instant::now();
                }
                (w.paused && w.slot.is_none(), refocus.then(|| (w.component.clone(), w.display)))
            };
            if needs_slot {
                let me = self.clone();
                tokio::spawn(async move {
                    let _ = me.attach_display(&pkg).await.map_err(|e| warn!("resume {pkg}: {e:#}"));
                    let label = me.entry_for(&pkg).label;
                    let h = me.inner.lock().await.windows.get(&pkg).map(|w| w.hwnd);
                    if let Some(h) = h {
                        ui::post(move || window::set_title(h, &label));
                    }
                });
            } else if let Some((Some(component), display)) = refocus {
                // Keyboard focus follows the active window (e.g. after Alt+Tab).
                if let Some(rt) = self.runtime.lock().await.clone() {
                    self.inner.lock().await.focus_display = display;
                    let _ = pkg::start_on_display(&rt.adb, &component, display).await;
                }
            }
        } else {
            // Throttling waits for eco_loop: a video or song may still be playing.
            let me = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let still = me.active.lock().unwrap().as_deref() == Some(pkg.as_str());
                if still {
                    *me.active.lock().unwrap() = None;
                }
            });
        }
    }

    async fn on_touched(self: &Arc<Self>, pkg: String) {
        let mut inner = self.inner.lock().await;
        if let Some(d) = inner.windows.get(&pkg).map(|w| w.display) {
            inner.focus_display = d;
        }
    }

    /// Task router: keep every app task in its own window, and close windows of exited apps.
    /// Only bookkeeping happens inline; actions run as separate tasks so a slow check or an
    /// adb round trip never delays the next event.
    async fn on_wm_event(self: &Arc<Self>, ev: WmEvent) {
        let mut inner = self.inner.lock().await;
        match ev {
            WmEvent::TaskCreated { task, root, display } => {
                inner.tasks.insert(task, TaskRec { root, display, pkg: None });
            }
            WmEvent::Activity { task, package } => {
                let t = inner.tasks.entry(task).or_insert(TaskRec { root: task, display: -1, pkg: None });
                t.pkg.get_or_insert(package);
                let me = self.clone();
                tokio::spawn(async move {
                    // Let the matching task_moved/to_front events land first.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    me.route(task).await;
                });
            }
            WmEvent::ToFront { task, display } => {
                if let Some(t) = inner.tasks.get_mut(&task) {
                    t.display = display;
                }
            }
            WmEvent::Moved { task, root, display } => {
                let t = inner.tasks.entry(task).or_insert(TaskRec { root, display, pkg: None });
                t.display = display;
                t.root = root;
            }
            WmEvent::Removed { task, display } => {
                if let Some(pkg) = inner.tasks.remove(&task).and_then(|t| t.pkg) {
                    let me = self.clone();
                    let at = Instant::now();
                    tokio::spawn(async move { me.maybe_app_exited(pkg, display, at).await });
                }
            }
        }
    }

    async fn route(self: &Arc<Self>, task: i32) {
        let (pkg, root, own) = {
            let mut inner = self.inner.lock().await;
            let Some(t) = inner.tasks.get(&task).cloned() else { return };
            let Some(pkg) = t.pkg.clone() else { return };
            if t.display < 0 || router::is_system_overlay(&pkg) || inner.suppressed(&pkg) {
                return;
            }
            if t.display == 0 && self.phone_open.load(Ordering::SeqCst) {
                return; // on the phone's screen, which is where the user opened it
            }
            if inner.moving.get(&task).is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return;
            }
            let owner = inner.windows.iter().find(|(_, w)| w.display == t.display).map(|(p, _)| p.clone());
            if owner.as_deref() == Some(pkg.as_str()) || (t.display != 0 && owner.is_none()) {
                return;
            }
            inner.moving.retain(|_, at| at.elapsed() < Duration::from_secs(10));
            inner.moving.insert(task, Instant::now());
            let own = inner.windows.get(&pkg).map(|w| (w.display, w.hwnd, w.slot.is_some()));
            (pkg, t.root, own)
        };
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        match own {
            Some((display, hwnd, true)) => {
                info!("router: moving task {task} ({pkg}) into its window (display {display})");
                let _ = rt.adb.sh(&format!("am display move-stack {root} {display}")).await;
                ui::post(move || window::focus(hwnd));
            }
            Some((_, _, false)) => {}
            None => {
                info!("router: opening a window for task {task} ({pkg})");
                self.inner.lock().await.suppress.insert(pkg.clone(), Instant::now() + Duration::from_secs(3));
                let known = { let s = self.state(); s.apps.contains_key(&pkg) || s.learned.contains_key(&pkg) };
                let entry = self.entry_for(&pkg);
                if let Ok(hwnd) = self.open_window(&entry).await {
                    if !known {
                        let (me, rt2, p) = (self.clone(), rt.clone(), pkg.clone());
                        tokio::spawn(async move {
                            if let Ok(e) = me.learn_app(&rt2, &p, false).await {
                                ui::post(move || window::set_identity(hwnd, &e));
                            }
                        });
                    }
                    if let Err(e) = self.attach_display(&pkg).await {
                        warn!("router: {e:#}");
                        self.close_window(&pkg, true).await;
                        return;
                    }
                    let display = self.inner.lock().await.windows.get(&pkg).map(|w| w.display).unwrap_or(-1);
                    if display > 0 {
                        let _ = rt.adb.sh(&format!("am display move-stack {root} {display}")).await;
                    }
                }
            }
        }
    }

    async fn maybe_app_exited(self: &Arc<Self>, pkg: String, display: i32, removed_at: Instant) {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let gone = {
            let inner = self.inner.lock().await;
            match inner.windows.get(&pkg) {
                Some(w) if w.display == display && !inner.suppressed(&pkg) && w.started_at < removed_at => {
                    !inner.tasks.values().any(|t| t.display == display)
                }
                _ => false,
            }
        };
        if gone {
            info!("{pkg} exited; closing its window");
            self.close_window(&pkg, true).await;
        }
    }

    async fn install(self: &Arc<Self>, path: PathBuf, launch: bool, reply: &Reply) -> Result<serde_json::Value> {
        let path = std::fs::canonicalize(&path).with_context(|| format!("{} not found", path.display()))?;
        let rt = self.runtime(reply).await?;
        reply.progress("Reading package…", None);
        let abis = rt.abis.clone();
        let p2 = path.clone();
        let set = tokio::task::spawn_blocking(move || apk::prepare(&p2, &abis, 320)).await??;
        let label = set.info.label.clone();
        reply.progress(format!("Installing {label} ({} file(s))…", set.apks.len()), Some(0.0));
        let r2 = reply.clone();
        let mut last = -1i32;
        pkg::install(&rt.adb, &set, |done, total| {
            let pct = (done * 100 / total.max(1)) as i32;
            if pct / 5 != last / 5 {
                last = pct;
                r2.progress(format!("Installing {label}… {pct}%"), Some(pct as f32 / 100.0));
            }
        })
        .await?;
        let package = set.info.package.clone();
        if let Err(e) = keep_installer(&package, &path) {
            warn!("keeping the installer of {package}: {e:#}");
        }
        let icon = set.icon.as_ref().and_then(|i| shell::save_icon(&package, i).ok());
        let size: u64 = set.apks.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        let entry = AppEntry {
            package: package.clone(),
            label: set.info.label.clone(),
            version: set.info.version_name.clone(),
            component: set.info.launcher.as_ref().map(|a| format!("{package}/{a}")),
            orientation: set.info.orientation,
            icon,
            size_bytes: size,
        };
        if entry.component.is_some() {
            shell::integrate(&entry)?;
        }
        let e2 = entry.clone();
        self.update_state(move |s| {
            s.apps.insert(e2.package.clone(), e2);
        });
        if launch && entry.component.is_some() {
            self.launch(&package, reply).await?;
        }
        Ok(json!({ "package": package, "label": entry.label, "version": entry.version }))
    }

    async fn uninstall(self: &Arc<Self>, pkg: &str, reply: &Reply) -> Result<serde_json::Value> {
        self.close_window(pkg, true).await;
        let rt = self.runtime(reply).await?;
        if pkg::is_installed(&rt.adb, pkg).await? {
            pkg::uninstall(&rt.adb, pkg).await?;
        }
        if let Some(e) = self.state().apps.get(pkg).cloned() {
            shell::remove(&e);
        }
        let _ = std::fs::remove_dir_all(paths::installers_dir().join(pkg));
        self.update_state(|s| {
            s.apps.remove(pkg);
            s.learned.remove(pkg);
        });
        Ok(json!({ "package": pkg }))
    }

    /// Adds Start Menu entries for apps installed inside Android (Google Play, F-Droid, ...).
    async fn sync(self: &Arc<Self>, reply: &Reply) -> Result<serde_json::Value> {
        let rt = self.runtime(reply).await?;
        let third = rt.adb.sh("pm list packages -3").await?;
        let mut want: Vec<String> = third.lines().filter_map(|l| l.strip_prefix("package:")).map(|s| s.trim().to_string()).collect();
        for p in ["com.android.vending", "com.android.settings"] {
            if pkg::is_installed(&rt.adb, p).await.unwrap_or(false) {
                want.push(p.to_string());
            }
        }
        let launchable: std::collections::HashSet<String> =
            pkg::launchable_apps(&rt.adb).await?.into_iter().map(|(p, _)| p).collect();
        let mut added = Vec::new();
        for p in want.into_iter().filter(|p| launchable.contains(p)) {
            if self.state().apps.contains_key(&p) {
                continue;
            }
            reply.progress(format!("Adding {p}…"), None);
            match self.learn_app(&rt, &p, true).await {
                Ok(e) => added.push(e.label),
                Err(e) => warn!("sync {p}: {e:#}"),
            }
        }
        Ok(json!({ "added": added }))
    }

    async fn hibernate(self: &Arc<Self>) -> Result<f64> {
        let _power = self.power.lock().await;
        let pkgs: Vec<String> = self.inner.lock().await.windows.keys().cloned().collect();
        for p in pkgs {
            self.close_window(&p, true).await;
        }
        let rt = self.runtime.lock().await.take();
        if rt.is_some() {
            self.phone_detach(phone::Power::Stopping).await;
        }
        let r = self.hibernate_vm(rt).await;
        self.phone_detach(phone::Power::Off).await;
        r
    }

    async fn hibernate_vm(&self, rt: Option<vm::Runtime>) -> Result<f64> {
        let vm = match rt {
            Some(rt) => {
                if !vm::window_healthy(&rt.adb).await {
                    warn!("stopping an unresponsive Android VM without saving it");
                    vm::terminate(&rt.vm).await;
                    vm::discard_quickboot_snapshot();
                    return Ok(0.0);
                }
                rt.vm
            }
            None => {
                // A VM this broker never got working (e.g. a failed start): save it only if it is
                // healthy, so a broken state never becomes the next quickboot snapshot.
                let Some(disc) = crate::emu::discover(paths::AVD_NAME) else { return Ok(0.0) };
                let vm = crate::emu::Vm::attach(disc.clone()).await?;
                if !vm::adb_healthy(disc.adb_port).await {
                    warn!("stopping an unresponsive Android VM without saving it");
                    vm::terminate(&vm).await;
                    vm::discard_quickboot_snapshot();
                    return Ok(0.0);
                }
                vm
            }
        };
        let took = vm.hibernate(Duration::from_secs(120)).await?;
        info!("VM hibernated in {took:?}");
        Ok(took.as_secs_f64())
    }

    /// Android is running or starting (a start holds the runtime lock for its whole boot).
    fn android_running(&self) -> bool {
        self.runtime.try_lock().map(|g| g.is_some()).unwrap_or(true)
    }

    /// Current phone settings, what this PC allows, and how full the phone is.
    async fn settings_info(&self) -> settings::Info {
        let host = crate::probe::probe();
        let current = self.state().profile.unwrap_or_else(|| crate::plan::profile_for(&host));
        let choices = crate::plan::config_choices(host.total_ram_mb, host.logical_cpus, &current);
        let rt = self.runtime.try_lock().ok().and_then(|g| g.clone());
        let used_mb = match rt {
            // df -k: filesystem, 1K-blocks, used, available, use%, mounted on
            Some(rt) => rt
                .adb
                .sh("df -k /data | tail -1")
                .await
                .ok()
                .and_then(|l| l.split_whitespace().nth(2)?.parse::<u64>().ok())
                .map(|kb| kb / 1024),
            None => None,
        };
        settings::Info {
            current,
            choices,
            host_ram_mb: host.total_ram_mb,
            host_cpus: host.logical_cpus,
            free_disk_gb: host.free_disk_mb as f64 / 1024.0,
            used_mb,
            camera_mic: self.state().settings.pc_camera_mic,
            clipboard: self.state().settings.share_clipboard,
        }
    }

    /// New memory / processor / storage / camera settings. The phone restarts with a full boot
    /// (the saved state belongs to the old hardware); a new storage size resets it, and the apps
    /// installed from files on this PC are installed again afterwards.
    async fn apply_config(
        self: &Arc<Self>,
        memory_mb: u32,
        cores: u32,
        data_gb: u32,
        camera_mic: bool,
        reply: &Reply,
    ) -> Result<serde_json::Value> {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        let st = self.state();
        let rt_cfg = st.runtime.clone().context("No Android runtime is set up yet. Run `droidport setup` first.")?;
        let old = st.profile.clone().unwrap_or_else(|| crate::plan::profile_for(&crate::probe::probe()));
        if (memory_mb, cores, data_gb, camera_mic) == (old.memory_mb, old.cores, old.data_gb, st.settings.pc_camera_mic) {
            return Ok(json!({ "changed": false }));
        }
        let new = crate::plan::VmProfile { memory_mb, cores, data_gb, gpu: old.gpu.clone() };
        let reset = data_gb != old.data_gb;
        let was_on = self.android_running();
        let h = self.phone.lock().await.hwnd;
        if let Some(rt) = self.runtime.lock().await.clone() {
            // The next start is a full boot, so everything apps wrote must reach the disk.
            reply.progress("Saving Android…", None);
            let _ = rt.adb.sh("sync").await;
        }
        self.hibernate().await?;
        crate::sdk::write_avd(&rt_cfg, &new)?;
        let n2 = new.clone();
        self.update_state(move |s| {
            s.profile = Some(n2);
            s.wipe_pending |= reset;
            s.settings.pc_camera_mic = camera_mic;
        });
        info!(
            "phone settings: {memory_mb} MB memory, {cores} processors, {data_gb} GB storage, camera/microphone {}{}",
            if camera_mic { "on" } else { "off" },
            if reset { " (resetting the phone)" } else { "" }
        );
        if was_on || reset {
            if let Some(h) = h {
                ui::post(move || phone::set_power(h, phone::Power::Starting("Restarting with the new settings…".into())));
            }
            self.runtime(&progress_to_phone(h, reply.clone())).await?;
            self.phone_attach().await;
        }
        Ok(json!({ "changed": true, "reset": reset }))
    }

    /// After a storage reset: apps installed from files on this PC go back on the phone; Start
    /// Menu entries of other apps the reset erased are removed.
    async fn reinstall_after_reset(self: &Arc<Self>) {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        let h = self.phone.lock().await.hwnd;
        let apps: Vec<AppEntry> = self.state().apps.values().cloned().collect();
        for (i, e) in apps.iter().enumerate() {
            match kept_installer(&e.package) {
                Some(kept) => {
                    if let Some(h) = h {
                        let s = format!("reinstalling {} ({}/{})…", e.label, i + 1, apps.len());
                        ui::post(move || phone::set_status(h, Some(s)));
                    }
                    match self.install(kept, false, &Reply::sink()).await {
                        Ok(_) => info!("reinstalled {} after the phone reset", e.package),
                        Err(err) => warn!("reinstalling {} after the phone reset: {err:#}", e.package),
                    }
                }
                None if !pkg::is_installed(&rt.adb, &e.package).await.unwrap_or(true) => {
                    info!("{} was erased by the phone reset; removing its Start Menu entry", e.package);
                    shell::remove(e);
                    self.update_state(|s| {
                        s.apps.remove(&e.package);
                    });
                }
                None => {}
            }
        }
        if let Some(h) = h {
            ui::post(move || phone::set_status(h, None));
        }
    }

    /// Opens (or focuses) the phone window; it shows Android whenever Android is running.
    async fn phone_show(self: &Arc<Self>) {
        let mut p = self.phone.lock().await;
        if let Some(h) = p.hwnd {
            ui::post(move || phone::focus(h));
            return;
        }
        let frames = match FrameShared::new() {
            Ok(f) => f,
            Err(e) => {
                warn!("phone: {e:#}");
                return;
            }
        };
        let power = match self.runtime.try_lock() {
            Ok(g) if g.is_some() => phone::Power::Starting("Connecting to phone…".into()),
            Ok(_) => phone::Power::Off,
            Err(_) => phone::Power::Starting("Android is starting…".into()),
        };
        let (tx, rx) = unbounded_channel();
        let f2 = frames.clone();
        let turns = self.phone_turns.load(Ordering::SeqCst);
        let hwnd = match ui::call(move || phone::create(f2, tx, power, turns)).await {
            Ok(Ok(h)) => h,
            Ok(Err(e)) | Err(e) => {
                warn!("phone window: {e:#}");
                return;
            }
        };
        p.hwnd = Some(hwnd);
        p.frames = Some(frames);
        drop(p);
        self.phone_open.store(true, Ordering::SeqCst);
        tokio::spawn(forward_input(self.clone(), rx));
        self.phone_attach().await;
    }

    /// Streams Android's main display into the phone window (when both exist). Aligns Display 0's
    /// rotation and captures an initial frame before showing frames, preventing startup
    /// auto-rotation, sideways frames, and black screens.
    async fn phone_attach(&self) {
        let _cfg = self.display_cfg.lock().await;
        let Some(rt) = self.runtime.lock().await.clone() else {
            if let Some(h) = self.phone.lock().await.hwnd {
                ui::post(move || phone::set_power(h, phone::Power::Off));
            }
            return;
        };
        let pid = rt.vm.disc.pid;
        let h = {
            let p = self.phone.lock().await;
            let (Some(h), Some(_)) = (p.hwnd, p.frames.as_ref()) else { return };
            if p.pump.as_ref().is_some_and(|(owner, j)| *owner == pid && !j.is_finished()) {
                return;
            }
            h
        };
        let want = self.phone_turns.load(Ordering::SeqCst);
        let actual = apply_display0_rotation(&rt.adb, want).await;
        self.phone_turns.store(actual, Ordering::SeqCst);
        let initial = frames::fetch_settled_frame(rt.vm.grpc.ctl.clone(), 0).await;
        if !self.runtime.lock().await.as_ref().is_some_and(|cur| cur.vm.disc.pid == pid) {
            return;
        }
        {
            let mut p = self.phone.lock().await;
            let (Some(cur_h), Some(frames)) = (p.hwnd, p.frames.clone()) else { return };
            if cur_h != h {
                return;
            }
            if let Some((_, j)) = p.pump.take() {
                j.abort();
            }
            // 0x0: Android's own resolution and orientation, unscaled.
            p.pump = Some((pid, frames::spawn_pump(rt.vm.grpc.ctl.clone(), 0, 0, 0, frames)));
        }
        ui::post(move || phone::attach_ready(h, actual, initial));
    }

    /// Turns the phone: rotates Android's main display, waits for WindowManager to commit, fetches
    /// a settled frame, and atomically updates the phone window.
    async fn phone_rotate(&self, turns: u8) {
        let _cfg = self.display_cfg.lock().await;
        let Some(rt) = self.runtime.lock().await.clone() else {
            let cur = self.phone_turns.load(Ordering::SeqCst);
            if let Some(h) = self.phone.lock().await.hwnd {
                ui::post(move || phone::complete_rotation(h, cur, None));
            }
            return;
        };
        let actual = apply_display0_rotation(&rt.adb, turns).await;
        self.phone_turns.store(actual, Ordering::SeqCst);
        let fresh = frames::fetch_settled_frame(rt.vm.grpc.ctl.clone(), 0).await;
        if let Some(h) = self.phone.lock().await.hwnd {
            ui::post(move || phone::complete_rotation(h, actual, fresh));
        }
    }

    /// The app drawer: home, then the launcher's swipe-up gesture (Android has no intent or key
    /// for it). `w`x`h` is the screen in its current orientation.
    async fn phone_all_apps(&self, w: u32, h: u32) {
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        let (x, from, to) = (w / 2, h * 86 / 100, h * 18 / 100);
        let cmd = format!("cmd input -d 0 keyevent 3; sleep 0.4; cmd input -d 0 swipe {x} {from} {x} {to} 250");
        if let Err(e) = rt.adb.sh(&cmd).await {
            warn!("opening all apps: {e:#}");
        }
    }

    async fn phone_open_settings(&self) {
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        let cmd = "cmd activity start-activity --user 0 --display 0 -a android.settings.SETTINGS -f 0x10000000";
        if let Err(e) = rt.adb.sh(cmd).await {
            warn!("opening Android Settings: {e:#}");
        }
    }

    /// Sets the phone's density for its current window size (see `phone_density`).
    async fn phone_zoom(&self, zoom: f32) {
        let _cfg = self.display_cfg.lock().await;
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        let out = tokio::time::timeout(Duration::from_secs(5), rt.adb.sh("wm density -d 0"))
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let (Some(physical), current) = parse_density(&out) else { return };
        let want = phone_density(physical, zoom);
        if current.unwrap_or(physical) == want {
            return;
        }
        let cmd = if want == physical { "wm density reset -d 0".to_string() } else { format!("wm density {want} -d 0") };
        match tokio::time::timeout(Duration::from_secs(5), rt.adb.sh(&cmd)).await {
            Ok(Ok(_)) => info!("phone density {want} (screen shown at {zoom:.2}x its default size)"),
            Ok(Err(e)) => warn!("phone density: {e:#}"),
            Err(_) => warn!("phone density: timed out"),
        }
    }

    /// Text copied on Windows goes onto Android's clipboard (while the phone runs).
    async fn clipboard_to_android(&self, text: String) {
        if !self.state().settings.share_clipboard {
            return;
        }
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        crate::debug!("clipboard: Windows -> Android ({} chars)", text.chars().count());
        if let Err(e) = rt.vm.grpc.ctl.clone().set_clipboard(crate::pb::ctl::ClipData { text }).await {
            warn!("clipboard to Android: {e}");
        }
    }

    async fn share_clipboard(&self, on: bool) {
        self.update_state(move |s| s.settings.share_clipboard = on);
        clipboard::set_enabled(on);
        info!("clipboard sharing {}", if on { "on" } else { "off" });
        if on {
            if let Ok(Some(text)) = ui::call(clipboard::windows_text_for_android).await {
                self.clipboard_to_android(text).await;
            }
        }
    }

    /// Mouse wheel: Android's own mouse scrolling at the pointer, so lists, pages and maps scroll
    /// natively. While one send runs, further wheel input adds up and goes out as one.
    async fn scroll(self: &Arc<Self>, pkg: Option<String>, x: i32, y: i32, v: f32, h: f32) {
        let display = match &pkg {
            None => 0,
            Some(p) => match self.inner.lock().await.windows.get(p) {
                Some(w) if w.slot.is_some() => w.display,
                _ => return,
            },
        };
        {
            let mut q = self.scrolls.lock().unwrap();
            let a = q.entry(display).or_default();
            (a.x, a.y, a.v, a.h) = (x, y, a.v + v, a.h + h);
            if a.sending {
                return;
            }
            a.sending = true;
        }
        let rt = self.runtime.lock().await.clone();
        loop {
            let next = {
                let mut q = self.scrolls.lock().unwrap();
                let a = q.entry(display).or_default();
                let next = (a.x, a.y, std::mem::take(&mut a.v), std::mem::take(&mut a.h));
                if rt.is_none() || (next.2 == 0.0 && next.3 == 0.0) {
                    a.sending = false;
                    return;
                }
                next
            };
            let (x, y, v, h) = next;
            let mut cmd = format!("cmd input mouse -d {display} scroll {x} {y}");
            if v != 0.0 {
                cmd.push_str(&format!(" --axis VSCROLL,{v:.3}"));
            }
            if h != 0.0 {
                cmd.push_str(&format!(" --axis HSCROLL,{h:.3}"));
            }
            if let Some(rt) = &rt {
                if let Err(e) = rt.adb.sh(&cmd).await {
                    warn!("scroll: {e:#}");
                }
            }
        }
    }

    async fn phone_detach(&self, power: phone::Power) {
        let mut p = self.phone.lock().await;
        if let Some((_, j)) = p.pump.take() {
            j.abort();
        }
        if let Some(h) = p.hwnd {
            ui::post(move || phone::set_power(h, power));
        }
    }

    /// The phone's power button. On resumes (or boots) Android and keeps it running until the
    /// user turns it off, across Windows restarts; off saves Android and frees its memory.
    async fn phone_power(self: &Arc<Self>, on: bool, reply: &Reply) -> Result<f64> {
        let _busy = self.mark_busy();
        let t0 = Instant::now();
        if !on {
            self.set_phone_kept_on(false);
            return self.hibernate().await;
        }
        self.set_phone_kept_on(true);
        let h = self.phone.lock().await.hwnd;
        if let Some(h) = h {
            ui::post(move || phone::set_power(h, phone::Power::Starting("Turning on…".into())));
        }
        if let Err(e) = self.runtime(&progress_to_phone(h, reply.clone())).await {
            self.set_phone_kept_on(false);
            self.phone_detach(phone::Power::Off).await;
            return Err(e);
        }
        self.phone_attach().await;
        Ok(t0.elapsed().as_secs_f64())
    }

    fn set_phone_kept_on(&self, on: bool) {
        self.phone_kept_on.store(on, Ordering::SeqCst);
        crate::win::restart_after_signin(on.then_some("phone --restore"));
    }

    async fn phone_closed(&self) {
        let mut p = self.phone.lock().await;
        if let Some((_, j)) = p.pump.take() {
            j.abort();
        }
        p.hwnd = None;
        p.frames = None;
        drop(p);
        self.phone_open.store(false, Ordering::SeqCst);
        if self.inner.lock().await.windows.is_empty() {
            *self.idle_since.lock().unwrap() = Some(Instant::now());
        }
    }

    /// Back / Home / Recents, always aimed at the phone's display (keyboard keys go to whichever
    /// display Android last focused, which may be an app window's).
    async fn phone_key(&self, code: i32) {
        let Some(rt) = self.runtime.lock().await.clone() else { return };
        if let Err(e) = rt.adb.sh(&format!("cmd input -d 0 keyevent {code}")).await {
            warn!("phone key {code}: {e:#}");
        }
    }

    /// App packages dropped on the phone (or picked from its menu); progress shows in its title.
    async fn phone_install(self: &Arc<Self>, files: Vec<PathBuf>) {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        let h = self.phone.lock().await.hwnd;
        let status = move |s: Option<String>| {
            if let Some(h) = h {
                ui::post(move || phone::set_status(h, s));
            }
        };
        let (mut installed, mut errors) = (Vec::new(), Vec::new());
        for f in &files {
            let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            status(Some(format!("Installing {name}…")));
            let (reply, mut rx) = Reply::channel();
            let fwd = tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if let ipc::Event::Progress { message, .. } = ev {
                        status(Some(message));
                    }
                }
            });
            let r = self.install(f.clone(), false, &reply).await;
            drop(reply);
            let _ = fwd.await;
            match r {
                Ok(v) => installed.push(v["label"].as_str().unwrap_or(&name).to_string()),
                Err(e) => errors.push(format!("{name}:\n{e:#}")),
            }
        }
        self.refresh_live().await;
        self.post_rows(None);
        if !errors.is_empty() {
            status(None);
            let text = errors.join("\n\n");
            ui::post(move || ui::error_box("Android Phone", &text));
        } else if !installed.is_empty() {
            status(Some(format!("Installed {}", installed.join(", "))));
            tokio::time::sleep(Duration::from_secs(4)).await;
            status(None);
        }
    }

    async fn status(&self) -> serde_json::Value {
        let rt = self.runtime.lock().await.clone();
        let phone_frames = self.phone.lock().await.frames.as_ref().map(|f| f.count.load(Ordering::Relaxed));
        let sound = match &rt {
            Some(r) => {
                let pid = r.vm.disc.pid;
                tokio::task::spawn_blocking(move || crate::win::playing_audio(pid)).await.unwrap_or(false)
            }
            None => false,
        };
        let inner = self.inner.lock().await;
        let windows: Vec<_> = inner
            .windows
            .iter()
            .map(|(p, w)| {
                json!({
                    "package": p, "slot": w.slot, "display": w.display,
                    "frames": w.frames.count.load(Ordering::Relaxed),
                    "client": [w.client.0, w.client.1, w.client.2],
                })
            })
            .collect();
        json!({
            "vm": rt.as_ref().map(|r| json!({
                "pid": r.vm.disc.pid, "grpc": r.vm.disc.grpc_port, "adb": r.vm.disc.adb_port,
                "abis": r.abis, "attach_or_boot_seconds": r.boot.as_secs_f64(),
            })),
            "windows": windows,
            "phone_frames": phone_frames,
            "playing_audio": sound,
            "eco": self.eco.load(Ordering::Relaxed),
        })
    }

    async fn handle(self: Arc<Self>, req: Request, reply: Reply) {
        let busy = self.mark_busy();
        let quitting = matches!(req, Request::Quit);
        let label = format!("{req:?}");
        let r: Result<serde_json::Value> = match req {
            Request::Ping => Ok(json!("pong")),
            Request::Launch { package } => self.launch(&package, &reply).await.map(|_| json!({})),
            Request::Install { path, launch } => self.install(PathBuf::from(path), launch, &reply).await,
            Request::Uninstall { package } => self.uninstall(&package, &reply).await,
            Request::List => Ok(json!(self.state().apps.values().collect::<Vec<_>>())),
            Request::Status => Ok(self.status().await),
            Request::Sync => self.sync(&reply).await,
            Request::Hibernate => {
                self.set_phone_kept_on(false);
                self.hibernate().await.map(|s| json!({ "seconds": s }))
            }
            Request::Quit => {
                self.set_phone_kept_on(false);
                self.hibernate().await.map(|_| json!({}))
            }
            Request::Phone { action } => match action.as_str() {
                "" | "open" => {
                    open_phone();
                    Ok(json!({}))
                }
                "on" | "restore" => self.phone_power(true, &reply).await.map(|s| json!({ "seconds": s })),
                // Open the phone window and turn the phone on (after Droidport was installed or updated).
                "start" => {
                    self.phone_show().await;
                    self.phone_power(true, &reply).await.map(|s| json!({ "seconds": s }))
                }
                "off" => self.phone_power(false, &reply).await.map(|s| json!({ "seconds": s })),
                "portrait" | "landscape" | "rotate" => {
                    if self.runtime.lock().await.is_none() {
                        Err(anyhow::anyhow!("the phone is off; turn it on first (droidport phone on)"))
                    } else {
                        let turns = match action.as_str() {
                            "portrait" => 0,
                            "landscape" => 1,
                            _ => (self.phone_turns.load(Ordering::SeqCst) + 1) % 2,
                        };
                        self.phone_rotate(turns).await;
                        Ok(json!({ "turns": self.phone_turns.load(Ordering::SeqCst) }))
                    }
                }
                other => Err(anyhow::anyhow!("unknown phone action `{other}` (use open, on, off, portrait, landscape or rotate)")),
            },
            Request::Config { memory_mb, cores, data_gb, camera_mic, clipboard } => {
                if let Some(on) = clipboard {
                    self.share_clipboard(on).await;
                }
                let info = self.settings_info().await;
                if memory_mb.is_none() && cores.is_none() && data_gb.is_none() && camera_mic.is_none() {
                    Ok(json!({
                        "current": info.current, "choices": info.choices, "used_mb": info.used_mb,
                        "host_ram_mb": info.host_ram_mb, "host_cpus": info.host_cpus, "free_disk_gb": info.free_disk_gb,
                        "camera_mic": info.camera_mic, "clipboard": info.clipboard,
                    }))
                } else {
                    let c = &info.current;
                    let (m, k, d) = (memory_mb.unwrap_or(c.memory_mb), cores.unwrap_or(c.cores), data_gb.unwrap_or(c.data_gb));
                    let ch = &info.choices;
                    if !ch.memory_mb.contains(&m) || !ch.cores.contains(&k) || !ch.data_gb.contains(&d) {
                        Err(anyhow::anyhow!(
                            "not available on this PC; memory (MB): {:?}, processors: {:?}, storage (GB): {:?}",
                            ch.memory_mb,
                            ch.cores,
                            ch.data_gb
                        ))
                    } else {
                        self.apply_config(m, k, d, camera_mic.unwrap_or(info.camera_mic), &reply).await
                    }
                }
            }
            Request::Shell { command } => match self.runtime(&reply).await {
                Ok(rt) => rt.adb.shell(&command).await.map(|o| {
                    json!({ "stdout": o.text(), "stderr": String::from_utf8_lossy(&o.stderr), "exit": o.exit_code })
                }),
                Err(e) => Err(e),
            },
            Request::Manage => {
                open_manager();
                Ok(json!({}))
            }
        };
        drop(busy);
        if let Err(e) = &r {
            warn!("{label} failed: {e:#}");
        }
        reply.done(r);
        if quitting {
            // Give the reply a moment to reach the client before the process exits.
            tokio::time::sleep(Duration::from_millis(200)).await;
            ui::quit();
        }
    }
}

/// Streams a window's input over one long-lived gRPC call (ordered, no per-event round trip).
async fn forward_input(broker: Arc<Broker>, mut rx: UnboundedReceiver<InputEvent>) {
    loop {
        let ctl = match broker.runtime.lock().await.as_ref() {
            Some(rt) => rt.vm.grpc.ctl.clone(),
            None => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let (tx, rx2) = tokio::sync::mpsc::channel::<InputEvent>(512);
        let stream = futures_util::stream::unfold(rx2, |mut r| async move { r.recv().await.map(|e| (e, r)) });
        let mut call = std::pin::pin!(async move { ctl.clone().stream_input_event(stream).await });
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Some(e) => if tx.send(e).await.is_err() { break },
                    None => return,
                },
                _ = &mut call => break,
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Android's package list, as seen by the last manager refresh.
#[derive(Clone, Default)]
struct Live {
    installed: std::collections::HashSet<String>,
    third_party: std::collections::HashSet<String>,
    /// Apps the manager lists: launchable apps the user installed, plus Play Store and Settings.
    listed: Vec<String>,
}

/// Built-in apps worth listing (entry points), alongside everything the user installed.
const BUILT_IN_LISTED: [&str; 2] = ["com.android.vending", "com.android.settings"];

fn mstatus(text: impl Into<String>, progress: Option<Option<f32>>) {
    let t = text.into();
    ui::post(move || manager::set_status(&t, progress));
}

/// Forwards a request's progress events to the manager's status line.
fn progress_to_status() -> Reply {
    let (reply, mut rx) = Reply::channel();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let ipc::Event::Progress { message, fraction } = ev {
                mstatus(message, Some(fraction));
            }
        }
    });
    reply
}

/// Forwards boot progress to the phone's screen and to `also` (whoever asked).
fn progress_to_phone(h: Option<SendHwnd>, also: Reply) -> Reply {
    let (reply, mut rx) = Reply::channel();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let ipc::Event::Progress { message, fraction } = ev {
                if let Some(h) = h {
                    let m = message.clone();
                    ui::post(move || phone::set_power(h, phone::Power::Starting(m)));
                }
                also.progress(message, fraction);
            }
        }
    });
    reply
}

impl Broker {
    async fn query_live(&self, rt: &vm::Runtime) -> Result<Live> {
        let parse = |s: &str| -> std::collections::HashSet<String> {
            s.lines().filter_map(|l| l.trim().strip_prefix("package:")).map(str::to_string).collect()
        };
        let installed = parse(&rt.adb.sh("pm list packages").await?);
        let third_party = parse(&rt.adb.sh("pm list packages -3").await?);
        let launchable: std::collections::HashSet<String> =
            pkg::launchable_apps(&rt.adb).await?.into_iter().map(|(p, _)| p).collect();
        let mut listed: Vec<String> = third_party.iter().filter(|p| launchable.contains(*p)).cloned().collect();
        listed.extend(BUILT_IN_LISTED.iter().filter(|p| launchable.contains(**p)).map(|p| p.to_string()));
        listed.sort();
        listed.dedup();
        Ok(Live { installed, third_party, listed })
    }

    fn manager_rows(&self) -> Vec<manager::Row> {
        let st = self.state();
        let live = self.live.lock().unwrap().clone();
        let system = |p: &str| match &live {
            Some(l) => !l.third_party.contains(p),
            None => BUILT_IN_LISTED.contains(&p),
        };
        let present = |p: &str| live.as_ref().is_none_or(|l| l.installed.contains(p));
        let mut seen = std::collections::HashSet::new();
        let mut rows = Vec::new();
        for (map, in_start) in [(&st.apps, true), (&st.learned, false)] {
            for e in map.values() {
                let missing = !present(&e.package);
                if missing && !(in_start && kept_installer(&e.package).is_some()) {
                    continue;
                }
                if seen.insert(e.package.clone()) {
                    rows.push(manager::Row {
                        package: e.package.clone(),
                        label: e.label.clone(),
                        version: e.version.clone(),
                        size_bytes: e.size_bytes,
                        icon: e.icon.clone(),
                        in_start,
                        system: system(&e.package),
                        missing,
                    });
                }
            }
        }
        if let Some(l) = &live {
            for p in &l.listed {
                if seen.insert(p.clone()) {
                    rows.push(manager::Row {
                        package: p.clone(),
                        label: p.rsplit('.').next().unwrap_or(p).to_string(),
                        version: String::new(),
                        size_bytes: 0,
                        icon: None,
                        in_start: false,
                        system: system(p),
                        missing: false,
                    });
                }
            }
        }
        rows.sort_by_key(|r| r.label.to_lowercase());
        rows
    }

    fn post_rows(&self, select: Option<String>) {
        let rows = self.manager_rows();
        ui::post(move || manager::set_rows(rows, select));
    }

    async fn idle_status(&self, prefix: Option<String>) -> String {
        let n = self.manager_rows().len();
        let running = self.android_running();
        let version = self.state().runtime.map(|r| format!("Android (API {})", r.api)).unwrap_or_else(|| "Android".into());
        let base = format!(
            "{n} app{} · {}",
            if n == 1 { "" } else { "s" },
            if running { format!("{version} running") } else { "phone is off (Refresh turns it on)".into() }
        );
        match prefix {
            Some(p) => format!("{p} · {base}"),
            None => base,
        }
    }

    async fn refresh_live(&self) {
        if let Some(rt) = self.runtime.lock().await.clone() {
            if let Ok(l) = self.query_live(&rt).await {
                *self.live.lock().unwrap() = Some(l);
            }
        }
    }

    async fn manager_refresh(self: &Arc<Self>, boot: bool) {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        self.post_rows(None);
        if !boot && !self.android_running() {
            // The phone is off: show what is known; Refresh (or turning the phone on) updates it.
            mstatus(self.idle_status(None).await, None);
            return;
        }
        mstatus("Checking Android…", Some(None));
        let rt = match self.runtime(&progress_to_status()).await {
            Ok(rt) => rt,
            Err(e) => {
                mstatus(format!("Android is not available: {e:#}"), None);
                return;
            }
        };
        match self.query_live(&rt).await {
            Ok(live) => {
                // Apps uninstalled from inside Android lose their Windows entries too, except
                // ones whose installer Droidport kept: Android lost those (e.g. a full boot
                // after an unclean shutdown) and opening them restores them.
                for e in self.state().apps.values().filter(|e| !live.installed.contains(&e.package)) {
                    if kept_installer(&e.package).is_some() {
                        info!("{} is missing from Android; opening it restores it", e.package);
                    } else {
                        info!("{} is no longer installed in Android; removing its Start Menu entry", e.package);
                        shell::remove(e);
                    }
                }
                self.update_state(|s| {
                    s.apps.retain(|p, _| live.installed.contains(p) || kept_installer(p).is_some());
                    s.learned.retain(|p, _| live.installed.contains(p));
                });
                let unknown: Vec<String> = {
                    let st = self.state();
                    live.listed.iter().filter(|p| !st.apps.contains_key(*p) && !st.learned.contains_key(*p)).cloned().collect()
                };
                *self.live.lock().unwrap() = Some(live);
                self.post_rows(None);
                for (i, p) in unknown.iter().enumerate() {
                    mstatus(
                        format!("Reading app details ({}/{}): {p}", i + 1, unknown.len()),
                        Some(Some(i as f32 / unknown.len() as f32)),
                    );
                    if let Err(e) = self.learn_app(&rt, p, false).await {
                        warn!("reading {p}: {e:#}");
                    }
                    self.post_rows(None);
                }
            }
            Err(e) => warn!("listing Android apps: {e:#}"),
        }
        mstatus(self.idle_status(None).await, None);
    }

    async fn manager_install(self: &Arc<Self>, files: Vec<PathBuf>) {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        let (mut installed, mut errors, mut last) = (Vec::new(), Vec::new(), None);
        for (i, f) in files.iter().enumerate() {
            let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            mstatus(format!("Installing {name} ({}/{})…", i + 1, files.len()), Some(None));
            match self.install(f.clone(), false, &progress_to_status()).await {
                Ok(v) => {
                    installed.push(v["label"].as_str().unwrap_or(&name).to_string());
                    last = v["package"].as_str().map(str::to_string);
                }
                Err(e) => errors.push(format!("{name}:\n{e:#}")),
            }
        }
        self.refresh_live().await;
        self.post_rows(last);
        let prefix = match installed.len() {
            0 => "Nothing installed".to_string(),
            1 => format!("Installed {}", installed[0]),
            n => format!("Installed {n} apps"),
        };
        mstatus(self.idle_status(Some(prefix)).await, None);
        if !errors.is_empty() {
            let text = errors.join("\n\n");
            ui::post(move || manager::error_box("Could not install", &text));
        }
    }

    async fn manager_uninstall(self: &Arc<Self>, pkg: String) {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        let label = self.entry_for(&pkg).label;
        mstatus(format!("Uninstalling {label}…"), Some(None));
        let r = self.uninstall(&pkg, &progress_to_status()).await;
        self.refresh_live().await;
        self.post_rows(None);
        match r {
            Ok(_) => mstatus(self.idle_status(Some(format!("Uninstalled {label}"))).await, None),
            Err(e) => {
                mstatus(self.idle_status(None).await, None);
                let text = format!("{e:#}");
                ui::post(move || manager::error_box("Could not uninstall", &text));
            }
        }
    }

    async fn manager_set_start(self: &Arc<Self>, pkg: String, on: bool) {
        let _op = self.op.lock().await;
        let _busy = self.mark_busy();
        let res: Result<()> = async {
            if on {
                match self.state().learned.get(&pkg).cloned() {
                    Some(e) => {
                        shell::integrate(&e)?;
                        self.update_state(|s| {
                            s.learned.remove(&pkg);
                            s.apps.insert(pkg.clone(), e);
                        });
                    }
                    None => {
                        let rt = self.runtime(&progress_to_status()).await?;
                        self.learn_app(&rt, &pkg, true).await?;
                    }
                }
            } else if let Some(e) = self.state().apps.get(&pkg).cloned() {
                shell::remove_shortcuts(&e);
                self.update_state(|s| {
                    s.apps.remove(&pkg);
                    s.learned.insert(pkg.clone(), e);
                });
            }
            Ok(())
        }
        .await;
        self.post_rows(Some(pkg.clone()));
        let label = self.entry_for(&pkg).label;
        match res {
            Ok(()) => {
                let what = if on { format!("Added {label} to Start") } else { format!("Removed {label} from Start") };
                mstatus(self.idle_status(Some(what)).await, None);
            }
            Err(e) => {
                mstatus(self.idle_status(None).await, None);
                let text = format!("{e:#}");
                ui::post(move || manager::error_box("Start Menu", &text));
            }
        }
    }
}

fn broker() -> Option<Arc<Broker>> {
    BROKER.get().cloned()
}

/// Opens (or focuses) the manager window and shows its list; Android is not turned on just
/// for that (Refresh does). Callable from any thread.
pub(crate) fn open_manager() {
    ui::post(|| {
        manager::show();
        if let Some(b) = broker() {
            spawn(async move { b.manager_refresh(false).await });
        }
    });
}

/// Opens (or focuses) the phone window. Callable from any thread.
pub(crate) fn open_phone() {
    if let Some(b) = broker() {
        spawn(async move { b.phone_show().await });
    }
}

/// Opens the "Phone settings" dialog. Callable from any thread.
pub(crate) fn open_settings() {
    if let Some(b) = broker() {
        spawn(async move {
            let info = b.settings_info().await;
            ui::post(move || settings::show(info));
        });
    }
}

pub(crate) fn manager_refresh() {
    if let Some(b) = broker() {
        spawn(async move { b.manager_refresh(true).await });
    }
}

pub(crate) fn manager_install(files: Vec<PathBuf>) {
    if let Some(b) = broker() {
        spawn(async move { b.manager_install(files).await });
    }
}

pub(crate) fn manager_uninstall(pkg: String) {
    if let Some(b) = broker() {
        spawn(async move { b.manager_uninstall(pkg).await });
    }
}

pub(crate) fn manager_set_start(pkg: String, on: bool) {
    if let Some(b) = broker() {
        spawn(async move { b.manager_set_start(pkg, on).await });
    }
}

pub(crate) fn manager_open(pkg: String) {
    if let Some(b) = broker() {
        spawn(async move {
            if let Err(e) = b.launch(&pkg, &Reply::sink()).await {
                let text = format!("{e:#}");
                ui::post(move || manager::error_box("Could not open app", &text));
            }
        });
    }
}

pub(crate) fn on_tray_manage() {
    open_manager();
}

pub(crate) fn on_tray_phone() {
    open_phone();
}

/// Label for the notification-area menu's power item.
pub(crate) fn android_running() -> bool {
    broker().is_some_and(|b| b.android_running())
}

pub(crate) fn on_tray_power() {
    if let Some(b) = broker() {
        spawn(async move {
            let on = !b.android_running();
            if let Err(e) = b.phone_power(on, &Reply::sink()).await {
                let text = format!("{e:#}");
                ui::post(move || ui::error_box("Android Phone", &text));
            }
        });
    }
}

pub(crate) fn on_tray_quit() {
    if let Some(b) = BROKER.get().cloned() {
        spawn(async move {
            b.set_phone_kept_on(false);
            let _ = b.hibernate().await;
            ui::quit();
        });
    } else {
        ui::quit();
    }
}

/// Windows is shutting down, restarting or signing out. Starts saving Android at once (the
/// broker is told before other apps, the emulator included) so it resumes intact next time;
/// otherwise the emulator is killed mid-session and the next start has to be a full boot.
pub(crate) fn on_session_ending(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::System::Shutdown::ShutdownBlockReasonCreate;
    if SESSION_ENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(b) = broker() else { return };
    unsafe {
        let _ = ShutdownBlockReasonCreate(hwnd, windows::core::w!("Saving Android so your apps and their data are kept"));
    }
    let done = Arc::new(AtomicBool::new(false));
    *SESSION_SAVED.lock().unwrap() = Some(done.clone());
    info!("Windows session is ending: saving Android");
    spawn(async move {
        match b.hibernate().await {
            Ok(s) if s > 0.0 => info!("saved Android for the session end in {s:.1}s"),
            Ok(_) => {}
            Err(e) => warn!("saving Android at session end: {e:#}"),
        }
        done.store(true, Ordering::SeqCst);
    });
}

/// The process can be terminated as soon as this returns, so wait for the save, still
/// dispatching messages (closing app windows happens on this thread).
pub(crate) fn on_session_end(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::System::Shutdown::ShutdownBlockReasonDestroy;
    on_session_ending(hwnd); // forced shutdowns can skip the query
    let done = SESSION_SAVED.lock().unwrap().clone();
    if let Some(done) = done {
        let deadline = Instant::now() + Duration::from_secs(60);
        ui::pump_until(|| done.load(Ordering::SeqCst) || Instant::now() >= deadline);
    }
    unsafe {
        let _ = ShutdownBlockReasonDestroy(hwnd);
    }
    ui::quit();
}

pub(crate) fn on_session_end_cancelled(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::System::Shutdown::ShutdownBlockReasonDestroy;
    SESSION_ENDING.store(false, Ordering::SeqCst);
    unsafe {
        let _ = ShutdownBlockReasonDestroy(hwnd);
    }
}

async fn accept_loop(mut server: tokio::net::windows::named_pipe::NamedPipeServer, broker: Arc<Broker>) {
    loop {
        if let Err(e) = server.connect().await {
            warn!("pipe connect: {e}");
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        let client = server;
        server = match ipc::create_server(false) {
            Ok(s) => s,
            Err(e) => {
                crate::error!("cannot create pipe instance: {e}");
                return;
            }
        };
        let b = broker.clone();
        tokio::spawn(async move {
            match ipc::read_request(client).await {
                Ok((req, reply)) => b.handle(req, reply).await,
                Err(e) => warn!("bad request: {e:#}"),
            }
        });
    }
}

/// Throttles Android (EcoQoS) only while it is idle: no Android window focused, no sound playing
/// and nothing being drawn. Music or a video in a window you are not typing in keeps full
/// speed, so it doesn't stutter.
/// Android -> Windows clipboard, for as long as this VM runs. The emulator reports Android's
/// copies as they happen; when the phone starts, Windows' current text goes to Android (the
/// newest copy wins).
async fn clipboard_pump(broker: Arc<Broker>, rt: vm::Runtime) {
    use futures_util::StreamExt;
    // Right away: the stream call itself only returns once Android copies something.
    clipboard::forget_android();
    if let Ok(Some(text)) = ui::call(clipboard::windows_text_for_android).await {
        broker.clipboard_to_android(text).await;
    }
    let alive = || crate::win::process_alive(rt.vm.disc.pid);
    while alive() {
        match rt.vm.grpc.ctl.clone().stream_clipboard(()).await {
            Ok(resp) => {
                let mut stream = resp.into_inner();
                while let Some(Ok(clip)) = stream.next().await {
                    crate::debug!("clipboard: Android -> Windows ({} chars)", clip.text.chars().count());
                    let text = clip.text;
                    ui::post(move || clipboard::on_android_change(text));
                }
            }
            Err(e) => crate::debug!("clipboard stream: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn eco_loop(broker: Arc<Broker>) {
    let mut last_frames = 0u64;
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let pid = broker.runtime.try_lock().ok().and_then(|g| g.as_ref().map(|rt| rt.vm.disc.pid));
        let Some(pid) = pid else { continue };
        let frames = broker.frames_shown().await;
        let drawing = std::mem::replace(&mut last_frames, frames) != frames;
        let focused = broker.active.lock().unwrap().is_some();
        let sound = !focused && !drawing && tokio::task::spawn_blocking(move || crate::win::playing_audio(pid)).await.unwrap_or(true);
        broker.set_eco(!focused && !drawing && !sound);
    }
}

async fn idle_loop(broker: Arc<Broker>) {
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        let minutes = broker.state().settings.idle_hibernate_minutes;
        if minutes == 0 || broker.busy.load(Ordering::SeqCst) > 0 {
            continue;
        }
        // A phone the user turned on, or is looking at, stays on.
        if broker.phone_kept_on.load(Ordering::SeqCst) || broker.phone_open.load(Ordering::SeqCst) {
            continue;
        }
        let Some(since) = *broker.idle_since.lock().unwrap() else { continue };
        if since.elapsed() < Duration::from_secs(minutes as u64 * 60) {
            continue;
        }
        if manager::is_open() {
            // The manager doesn't need Android running: free its memory, keep the window.
            if broker.runtime.lock().await.is_some() {
                info!("idle for {minutes} min: hibernating Android (the manager stays open)");
                let _ = broker.hibernate().await;
                mstatus(broker.idle_status(None).await, None);
            }
            continue;
        }
        info!("idle for {minutes} min: hibernating Android and exiting");
        let _ = broker.hibernate().await;
        ui::quit();
        return;
    }
}

/// Entry point of the broker process. `first` is executed once the broker is up (so a Start
/// Menu launch that has to start the broker doesn't pay for a second process).
pub fn run(first: Option<Request>) -> Result<()> {
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    use windows::Win32::UI::Input::Pointer::EnableMouseInPointer;
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, TranslateMessage};

    crate::logx::init("host", false);
    paths::ensure_dirs()?;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = EnableMouseInPointer(true);
        // First in the application shutdown order (0x300-0x3FF), ahead of the emulator, so
        // Android can be saved while it is still running.
        let _ = windows::Win32::System::Threading::SetProcessShutdownParameters(0x3FF, 0);
    }
    shell::com_init();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().thread_name("droidport").build()?;
    let _ = RT.set(rt.handle().clone());
    let server = {
        let _g = rt.enter();
        match ipc::create_server(true) {
            Ok(s) => s,
            Err(_) => {
                // Another broker owns the pipe: hand the request over and exit.
                if let Some(req) = first {
                    rt.block_on(ipc::call(&req, |_| {}))?;
                }
                return Ok(());
            }
        }
    };
    let controller = ui::init_controller()?;
    if let Some(icon) = ui::icon_from_rgba(&ui::droidport_icon(32)) {
        ui::tray_add(icon, "Droidport — Android idle");
    }
    let (wm_tx, mut wm_rx) = unbounded_channel::<WmEvent>();
    let broker = Arc::new(Broker::new(wm_tx));
    let _ = BROKER.set(broker.clone());
    let (tx, mut ui_rx) = unbounded_channel::<UiEvent>();
    let _ = UI_TX.set(tx);
    clipboard::set_enabled(broker.state().settings.share_clipboard);
    clipboard::listen(controller);
    info!("broker started (pid {})", std::process::id());

    rt.spawn(accept_loop(server, broker.clone()));
    rt.spawn(idle_loop(broker.clone()));
    rt.spawn(eco_loop(broker.clone()));
    {
        let b = broker.clone();
        rt.spawn(async move {
            while let Some(ev) = wm_rx.recv().await {
                b.on_wm_event(ev).await;
            }
        });
    }
    {
        let b = broker.clone();
        rt.spawn(async move {
            while let Some(ev) = ui_rx.recv().await {
                let b = b.clone();
                match ev {
                    UiEvent::Resized { pkg, w, h, dpi } => tokio::spawn(async move { b.on_resize(pkg, w, h, dpi).await }),
                    UiEvent::Focus { pkg, active } => tokio::spawn(async move { b.on_focus(pkg, active).await }),
                    UiEvent::Touched { pkg } => tokio::spawn(async move { b.on_touched(pkg).await }),
                    UiEvent::Closed { pkg } => tokio::spawn(async move { b.close_window(&pkg, false).await }),
                    UiEvent::Reattach { pkg } => tokio::spawn(async move {
                        if let Err(e) = b.attach_display(&pkg).await {
                            warn!("re-attaching {pkg}: {e:#}");
                        }
                    }),
                    UiEvent::ManagerClosed => tokio::spawn(async move {
                        // Start the idle countdown now that nothing is on screen.
                        if b.inner.lock().await.windows.is_empty() {
                            *b.idle_since.lock().unwrap() = Some(Instant::now());
                        }
                    }),
                    UiEvent::PhonePower { on } => tokio::spawn(async move {
                        if let Err(e) = b.phone_power(on, &Reply::sink()).await {
                            warn!("phone power {}: {e:#}", if on { "on" } else { "off" });
                            let text = format!("{e:#}");
                            ui::post(move || ui::error_box("Android Phone", &text));
                        }
                    }),
                    UiEvent::PhoneKey { code } => tokio::spawn(async move { b.phone_key(code).await }),
                    UiEvent::PhoneRotate { turns } => tokio::spawn(async move { b.phone_rotate(turns).await }),
                    UiEvent::PhoneAllApps { w, h } => tokio::spawn(async move { b.phone_all_apps(w, h).await }),
                    UiEvent::PhoneSettings => tokio::spawn(async move { b.phone_open_settings().await }),
                    UiEvent::PhoneZoom { zoom } => tokio::spawn(async move { b.phone_zoom(zoom).await }),
                    UiEvent::Scroll { pkg, x, y, v, h } => tokio::spawn(async move { b.scroll(pkg, x, y, v, h).await }),
                    UiEvent::ClipboardToAndroid { text } => tokio::spawn(async move { b.clipboard_to_android(text).await }),
                    UiEvent::ShareClipboard { on } => tokio::spawn(async move { b.share_clipboard(on).await }),
                    UiEvent::PhoneFocus { active } => tokio::spawn(async move {
                        if active {
                            // Apps in their own windows re-take keyboard focus when activated.
                            b.inner.lock().await.focus_display = 0;
                        }
                        b.on_focus(PHONE_KEY.to_string(), active).await;
                    }),
                    UiEvent::PhoneClosed => tokio::spawn(async move { b.phone_closed().await }),
                    UiEvent::PhoneInstall { files } => tokio::spawn(async move { b.phone_install(files).await }),
                    UiEvent::ApplySettings { memory_mb, cores, data_gb, camera_mic } => tokio::spawn(async move {
                        if let Err(e) = b.apply_config(memory_mb, cores, data_gb, camera_mic, &Reply::sink()).await {
                            warn!("phone settings: {e:#}");
                            let text = format!("{e:#}");
                            ui::post(move || ui::error_box("Phone settings", &text));
                        }
                    }),
                    UiEvent::ReinstallAfterReset => tokio::spawn(async move { b.reinstall_after_reset().await }),
                };
            }
        });
    }
    if let Err(e) = shell::ensure_phone_shortcut() {
        warn!("phone shortcut: {e:#}");
    }
    if let Some(req) = first {
        let b = broker.clone();
        // Sign-in restore runs unattended: failures are logged, not shown.
        let quiet = matches!(&req, Request::Phone { action } if action == "restore");
        rt.spawn(async move {
            // This request came from a Start Menu / Installed apps / file-association click that
            // also started the broker, so nobody is listening on the pipe: show errors directly.
            let (reply, mut rx) = Reply::channel();
            b.handle(req, reply).await;
            while let Some(ev) = rx.recv().await {
                if let ipc::Event::Done { ok: false, error, .. } = ev {
                    let text = error.unwrap_or_else(|| "The request failed.".into());
                    if !quiet {
                        ui::post(move || ui::error_box("Droidport", &text));
                    }
                }
            }
        });
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if manager::pre_translate(&msg) || settings::pre_translate(&msg) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    ui::tray_remove();
    info!("broker exiting");
    rt.shutdown_timeout(Duration::from_secs(2));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_density, parse_display0_rotation, phone_density};

    #[test]
    fn phone_density_keeps_icons_their_default_size() {
        assert_eq!(phone_density(320, 1.0), 320, "default size: Android's own density");
        assert_eq!(phone_density(320, 0.6), 320, "smaller window: zoom out, never bigger icons");
        assert_eq!(phone_density(320, 1.01), 320, "tiny changes don't re-layout Android");
        assert_eq!(phone_density(320, 2.0), 160, "twice the size: twice the room, same icon size");
        assert_eq!(phone_density(320, 1.5) % 8, 0);
        assert_eq!(phone_density(320, 10.0), 120, "floor");
        assert_eq!(phone_density(320, f32::NAN), 320);
    }

    #[test]
    fn reads_wm_density() {
        assert_eq!(parse_density("Physical density: 320\n"), (Some(320), None));
        assert_eq!(parse_density("Physical density: 320\r\nOverride density: 160\r\n"), (Some(320), Some(160)));
        assert_eq!(parse_density(""), (None, None));
    }

    #[test]
    fn parses_display0_rotation_and_ignores_other_displays_and_fields() {
        // Display 2 appears before Display 0, and Display 0 lists mLandscapeRotation first.
        let dump = "\
  Display: mDisplayId=2 (organized)
    mRotation=ROTATION_90
  Display: mDisplayId=0 (organized)
    mLandscapeRotation=ROTATION_90 mSeascapeRotation=ROTATION_270
    mRotation=0 mLastOrientation=-1
";
        assert_eq!(parse_display0_rotation(dump), Some(0));

        // Display 0 has no rotation line; must NOT fall through to Display 3.
        let missing = "\
  Display: mDisplayId=0 (organized)
    mLandscapeRotation=ROTATION_90
  Display: mDisplayId=3 (organized)
    mRotation=1
";
        assert_eq!(parse_display0_rotation(missing), None);

        // Symbolic ROTATION_* tokens and trailing punctuation.
        assert_eq!(
            parse_display0_rotation("  Display: mDisplayId=0\n    mRotation=ROTATION_270,\n"),
            Some(3)
        );
        // Single-display fallback without Display header.
        assert_eq!(parse_display0_rotation("    mRotation=ROTATION_180\n"), Some(2));
        assert_eq!(parse_display0_rotation(""), None);
    }
}
