//! Android Emulator engine: discovery, launch, lifecycle (boot / pause / hibernate).

pub mod grpc;

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::pb::ctl::{VmRunState, vm_run_state::RunState};
use crate::{info, paths, warn, win};

pub use grpc::Grpc;

/// Contents of the emulator's advertisement file (%TEMP%\avd\running\pid_<pid>.ini).
#[derive(Debug, Clone)]
pub struct Discovery {
    pub pid: u32,
    pub grpc_port: u16,
    pub token: Option<String>,
    pub console_port: u16,
    pub adb_port: u16,
    pub avd_id: String,
}

pub fn discovery_dir() -> PathBuf {
    std::env::temp_dir().join("avd").join("running")
}

fn parse_ini(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

pub fn discover(avd_id: &str) -> Option<Discovery> {
    let dir = std::fs::read_dir(discovery_dir()).ok()?;
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(pid) = name
            .strip_prefix("pid_")
            .and_then(|s| s.strip_suffix(".ini"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        let ini = parse_ini(&text);
        if ini.get("avd.id").map(String::as_str) != Some(avd_id) || !win::process_alive(pid) {
            continue;
        }
        let port = |k: &str| ini.get(k).and_then(|v| v.parse::<u16>().ok());
        let (Some(grpc_port), Some(console_port), Some(adb_port)) =
            (port("grpc.port"), port("port.serial"), port("port.adb"))
        else {
            continue;
        };
        return Some(Discovery {
            pid,
            grpc_port,
            token: ini.get("grpc.token").cloned(),
            console_port,
            adb_port,
            avd_id: avd_id.to_string(),
        });
    }
    None
}

/// Everything needed to launch the VM. Derived from the host plan (see `plan.rs`).
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub sdk_root: PathBuf,
    pub avd: String,
    pub gpu: String,
    pub memory_mb: u32,
    pub cores: u32,
    pub cold_boot: bool,
    pub audio: bool,
    /// Host webcam (emulator label such as "webcam0") used as Android's front camera.
    pub webcam: Option<String>,
    /// Android's microphone hears the PC's microphone (otherwise it records silence).
    pub host_mic: bool,
    /// Headless (-no-window) or hidden Qt UI (-qt-hide-window). The Qt path is required for
    /// correct secondary-display geometry in screenshots on current emulator builds.
    pub qt_hidden: bool,
    pub extra: Vec<String>,
}

/// Records how the VM that produces the current saved state was launched.
const LAUNCH_FILE: &str = "droidport-launch.txt";

/// The launch arguments that shape the VM's hardware, without ports and one-off flags. A saved
/// state is resumed only by a VM launched with the same ones; otherwise the emulator would
/// try to load it, fail after rolling the disks back, and boot anyway.
fn launch_fingerprint(args: &[String]) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut skip = false;
    for a in args {
        if std::mem::take(&mut skip) {
            continue;
        }
        match a.as_str() {
            "-grpc" | "-ports" => skip = true,
            "-no-snapshot-load" | "-wipe-data" => {}
            other => out.push(other),
        }
    }
    out.join(" ")
}

fn port_free(p: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", p)).is_ok()
}

/// Console ports must be even and in [5554, 5682]; adb uses console+1. We search from the top
/// of the range to stay clear of developer emulators that start at 5554.
fn pick_console_port() -> Result<u16> {
    (5554..=5682u16)
        .rev()
        .step_by(2)
        .find(|p| port_free(*p) && port_free(p + 1))
        .context("no free emulator console port in 5554..5682")
}

fn pick_grpc_port() -> Result<u16> {
    (8654..8754u16).find(|p| port_free(*p)).context("no free gRPC port")
}

pub fn emulator_exe(sdk_root: &Path) -> PathBuf {
    sdk_root.join("emulator").join("emulator.exe")
}

pub fn avd_dir(avd: &str) -> PathBuf {
    paths::avd_home().join(format!("{avd}.avd"))
}

/// Present while Droidport is saving the VM; left behind if that save never finished.
const SAVING_MARKER: &str = "droidport-saving";

fn snapshot_dir(avd_dir: &Path) -> PathBuf {
    avd_dir.join("snapshots").join("default_boot")
}

/// Why the quickboot snapshot must not be resumed, if it must not.
///
/// The emulator maps guest RAM onto `ram.img` while it runs and marks the file clean only when a
/// save completes, so `ram.img.dirty` means the last session ended without one (crash, kill,
/// Windows shutdown). Loading such a snapshot fails only *after* the emulator has rolled every
/// disk back to it, silently discarding everything since the last save, and then it cold boots
/// anyway. The disks keep that stale snapshot even when its folder is gone or incomplete, so a
/// resume is allowed only when a complete, cleanly saved snapshot is present. Droidport's own
/// marker covers a save that was cut short.
pub fn snapshot_problem(avd_dir: &Path) -> Option<&'static str> {
    let snap = snapshot_dir(avd_dir);
    if !snap.is_dir() {
        return Some("there is no saved state");
    }
    if avd_dir.join(SAVING_MARKER).exists() {
        return Some("saving it was interrupted");
    }
    if snap.join("ram.img.dirty").exists() {
        return Some("Android was not shut down cleanly");
    }
    if ["snapshot.pb", "ram.bin", "hardware.ini"].iter().any(|f| !snap.join(f).is_file()) {
        return Some("the saved state is incomplete");
    }
    None
}

/// Whether the emulator completed a save at or after `since`: a fresh `snapshot.pb` and a RAM
/// file it marked clean.
fn snapshot_saved_since(avd_dir: &Path, since: std::time::SystemTime) -> bool {
    let snap = snapshot_dir(avd_dir);
    let fresh = std::fs::metadata(snap.join("snapshot.pb"))
        .and_then(|m| m.modified())
        .is_ok_and(|t| t + Duration::from_secs(2) >= since);
    fresh && !snap.join("ram.img.dirty").exists()
}

/// Deletes the quickboot snapshot so the next start is a full boot from the current disks.
/// Callers must still force that full boot: files a dying emulator holds may survive this.
pub fn discard_snapshot(avd_dir: &Path) -> bool {
    let _ = std::fs::remove_file(avd_dir.join(SAVING_MARKER));
    let dir = snapshot_dir(avd_dir);
    for _ in 0..20 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    warn!("could not fully remove {}", dir.display());
    false
}

/// Keeps the previous emulator logs (emulator.1.log is the newest) for diagnosing past failures.
fn rotate_log(path: &Path, keep: u32) {
    let numbered = |i: u32| path.with_extension(format!("{i}.log"));
    for i in (1..keep).rev() {
        let _ = std::fs::rename(numbered(i), numbered(i + 1));
    }
    let _ = std::fs::rename(path, numbered(1));
}

/// Isolated environment: private AVD home + user home (keys, settings), and an adb server
/// port nobody listens on so the VM never shows up in (or fights with) a developer's adb.
pub fn emulator_env(sdk_root: &Path) -> Vec<(String, String)> {
    let s = |p: &Path| p.to_string_lossy().to_string();
    vec![
        ("ANDROID_SDK_ROOT".into(), s(sdk_root)),
        ("ANDROID_HOME".into(), s(sdk_root)),
        ("ANDROID_AVD_HOME".into(), s(&paths::avd_home())),
        ("ANDROID_USER_HOME".into(), s(&paths::user_home())),
        ("ANDROID_EMULATOR_HOME".into(), s(&paths::user_home())),
        ("ANDROID_ADB_SERVER_PORT".into(), "5136".into()),
    ]
}

/// Starts the emulator headless and returns once it has advertised its gRPC endpoint.
pub fn spawn(spec: &LaunchSpec) -> Result<Discovery> {
    let exe = emulator_exe(&spec.sdk_root);
    if !exe.exists() {
        bail!("emulator not found at {}", exe.display());
    }
    let avd_dir = avd_dir(&spec.avd);
    if canonicalize_avd_config(&avd_dir)? {
        info!("removed persisted secondary displays from config.ini");
    }
    enable_save_on_exit(&avd_dir)?;
    let mut cold_boot = spec.cold_boot;
    if let Some(why) = snapshot_problem(&avd_dir) {
        if snapshot_dir(&avd_dir).exists() || avd_dir.join(SAVING_MARKER).exists() {
            warn!("not resuming the saved Android state ({why}); doing a full boot from the current disks so nothing is rolled back");
            discard_snapshot(&avd_dir);
        }
        cold_boot = true;
    }
    let _ = std::fs::remove_file(avd_dir.join(SAVING_MARKER));
    // The emulator only accepts an SDK root that has a platform-tools folder (it may be empty).
    if spec.sdk_root == paths::sdk_dir() {
        std::fs::create_dir_all(spec.sdk_root.join("platform-tools"))?;
    }
    if crate::adb::auth::ensure_key(&paths::user_home())? {
        info!("generated Droidport's adb key pair");
    }
    let console = pick_console_port()?;
    let grpc = pick_grpc_port()?;
    let log_path = paths::logs_dir().join("emulator.log");
    rotate_log(&log_path, 3);
    let log = std::fs::File::create(&log_path)?;
    let mut args: Vec<String> = vec![
        "-avd".into(),
        spec.avd.clone(),
        if spec.qt_hidden { "-qt-hide-window".into() } else { "-no-window".into() },
        "-grpc".into(),
        grpc.to_string(),
        "-grpc-use-token".into(),
        "-ports".into(),
        format!("{console},{}", console + 1),
        "-no-boot-anim".into(),
        "-gpu".into(),
        spec.gpu.clone(),
        "-memory".into(),
        spec.memory_mb.to_string(),
        "-cores".into(),
        spec.cores.to_string(),
        "-no-metrics".into(),
        "-skip-adb-auth".into(),
        "-netfast".into(),
        // Guest Vulkan (used by Chromium/WebView when present) makes the emulator refuse to save
        // ("UNSUPPORTED_VK_APP"), which would turn every "off" into a slow full boot. Apps render
        // through OpenGL ES instead, which saves and resumes normally.
        "-feature".into(),
        "-Vulkan".into(),
    ];
    // Android opens the camera and microphone only when an app asks (with its permission
    // prompt), and Windows shows its camera / microphone indicators while they are in use. The
    // emulator gives one webcam to only one camera, so the PC's (user-facing) webcam is the front
    // camera, as on a phone; the back camera is the emulator's synthetic one, so apps that insist
    // on a back camera still open.
    let (front, back) = match &spec.webcam {
        Some(w) => (w.clone(), "emulated".to_string()),
        None => ("none".to_string(), "none".to_string()),
    };
    args.extend(["-camera-back".into(), back, "-camera-front".into(), front]);
    if spec.host_mic {
        args.push("-allow-host-audio".into());
    }
    if !spec.audio {
        args.push("-no-audio".into());
    }
    let fingerprint = launch_fingerprint(&args);
    let fp_path = avd_dir.join(LAUNCH_FILE);
    if !cold_boot && std::fs::read_to_string(&fp_path).ok().as_deref() != Some(fingerprint.as_str()) {
        warn!("Android's launch settings changed since it was saved; doing a full boot from the current disks");
        discard_snapshot(&avd_dir);
        cold_boot = true;
    }
    std::fs::write(&fp_path, &fingerprint)?;
    if cold_boot {
        args.push("-no-snapshot-load".into());
    }
    args.extend(spec.extra.iter().cloned());
    info!("launching emulator: {} {}", exe.display(), args.join(" "));
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    win::std_handles_noninheritable();
    let mut child = std::process::Command::new(&exe)
        .args(&args)
        .envs(emulator_env(&spec.sdk_root))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .with_context(|| format!("starting {}", exe.display()))?;

    // The emulator advertises itself once its VM is configured. That usually takes a few
    // seconds, but resetting a large storage partition (-wipe-data) can take minutes first. Wait
    // while the emulator is alive, and fail fast if it exits.
    const LIMIT: Duration = Duration::from_secs(600);
    let t0 = Instant::now();
    let mut exited_at: Option<Instant> = None;
    loop {
        if let Some(d) = discover(&spec.avd) {
            if d.grpc_port == grpc {
                return Ok(d);
            }
        }
        if exited_at.is_none() {
            if let Ok(Some(status)) = child.try_wait() {
                exited_at = Some(Instant::now());
                warn!("emulator launcher exited during start-up ({status})");
            }
        }
        // Grace period in case the launcher hands over to the VM process and exits.
        if exited_at.is_some_and(|t| t.elapsed() > Duration::from_secs(15)) {
            bail!("the Android emulator stopped while starting; see {}", log_path.display());
        }
        if t0.elapsed() > LIMIT {
            let _ = child.kill();
            bail!("Android did not start within {} minutes; see {}", LIMIT.as_secs() / 60, log_path.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Live handle to a running VM.
#[derive(Clone)]
pub struct Vm {
    pub disc: Discovery,
    pub grpc: Grpc,
}

impl Vm {
    pub async fn attach(disc: Discovery) -> Result<Self> {
        let grpc = Grpc::connect(disc.grpc_port, disc.token.as_deref()).await?;
        Ok(Self { disc, grpc })
    }

    pub async fn booted(&self) -> bool {
        let mut ctl = self.grpc.ctl.clone();
        ctl.get_status(()).await.map(|r| r.into_inner().booted).unwrap_or(false)
    }

    pub async fn wait_booted(&self, timeout: Duration) -> Result<Duration> {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if self.booted().await {
                return Ok(t0.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        bail!("VM did not finish booting within {timeout:?}")
    }

    pub async fn run_state(&self) -> Result<RunState> {
        let mut ctl = self.grpc.ctl.clone();
        Ok(ctl.get_vm_state(()).await?.into_inner().state())
    }

    pub async fn set_run_state(&self, state: RunState) -> Result<()> {
        let mut ctl = self.grpc.ctl.clone();
        ctl.set_vm_state(VmRunState { state: state as i32 }).await?;
        Ok(())
    }

    /// Hibernate: graceful shutdown that persists RAM+device state to the quickboot snapshot,
    /// so the next start is a few-second restore instead of a cold boot.
    ///
    /// Secondary displays are removed first: the emulator persists them into config.ini and
    /// the snapshot records the boot-time hardware config, so leaving them in place makes the
    /// next boot's hardware differ from the snapshot's and forces a cold boot.
    pub async fn hibernate(&self, timeout: Duration) -> Result<Duration> {
        let t0 = Instant::now();
        let started = std::time::SystemTime::now();
        // Cleared only once the emulator has exited after writing a complete snapshot; if this
        // process or the emulator dies first, the next start knows not to trust the snapshot.
        let avd_dir = avd_dir(&self.disc.avd_id);
        let marker = avd_dir.join(SAVING_MARKER);
        let _ = std::fs::write(&marker, b"");
        let mut ctl = self.grpc.ctl.clone();
        let removed = ctl
            .set_display_configurations(crate::pb::ctl::DisplayConfigurations::default())
            .await
            .is_ok();
        if removed {
            // Let Android finish tearing down the app displays before its state is frozen.
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
        // The call may never return because the server goes away; don't wait on it.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            ctl.set_vm_state(VmRunState { state: RunState::Shutdown as i32 }),
        )
        .await;
        while t0.elapsed() < timeout {
            if !win::process_alive(self.disc.pid) {
                if snapshot_saved_since(&avd_dir, started) {
                    let _ = std::fs::remove_file(&marker);
                } else {
                    warn!("Android stopped without completing its save; the next start will be a full boot");
                }
                return Ok(t0.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        warn!("VM did not exit within {timeout:?}; terminating (the next start will be a full boot)");
        win::kill_process(self.disc.pid);
        bail!("hibernate timed out")
    }
}

/// Persist "save quickboot state on exit" for our AVD so hibernation always produces a snapshot.
pub fn enable_save_on_exit(avd_dir: &Path) -> Result<()> {
    std::fs::write(avd_dir.join("quickbootChoice.ini"), "saveOnExit = true\n")?;
    Ok(())
}

/// Removes persisted secondary-display keys so every boot starts from the same hardware
/// config, which is what makes quickboot snapshots loadable across sessions.
pub fn canonicalize_avd_config(avd_dir: &Path) -> Result<bool> {
    let path = avd_dir.join("config.ini");
    let text = std::fs::read_to_string(&path)?;
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            let k = l.split('=').next().unwrap_or("").trim();
            !(k.starts_with("hw.display") && k.as_bytes().get(10).is_some_and(|c| c.is_ascii_digit()))
        })
        .collect();
    let changed = kept.len() != text.lines().count();
    if changed {
        std::fs::write(&path, kept.join("\n") + "\n")?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn launch_fingerprint_ignores_ports_and_one_off_flags() {
        let a = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        let base = super::launch_fingerprint(&a("-avd x -grpc 8654 -ports 5682,5683 -memory 4096 -camera-front none"));
        assert_eq!(base, "-avd x -memory 4096 -camera-front none");
        let other_ports = super::launch_fingerprint(&a("-avd x -grpc 8655 -ports 5680,5681 -memory 4096 -camera-front none -no-snapshot-load -wipe-data"));
        assert_eq!(base, other_ports);
        let webcam = super::launch_fingerprint(&a("-avd x -grpc 8654 -ports 5682,5683 -memory 4096 -camera-front webcam0"));
        assert_ne!(base, webcam);
    }
    #[test]
    fn snapshot_trusted_only_after_a_completed_save() {
        let avd = std::env::temp_dir().join(format!("dp-snap-{}", std::process::id()));
        let snap = avd.join("snapshots").join("default_boot");
        let _ = std::fs::remove_dir_all(&avd);
        std::fs::create_dir_all(&avd).unwrap();
        assert!(super::snapshot_problem(&avd).is_some(), "no snapshot: full boot, never a rollback to one inside the disks");
        std::fs::create_dir_all(&snap).unwrap();
        for f in ["snapshot.pb", "ram.bin", "hardware.ini", "ram.img"] {
            std::fs::write(snap.join(f), b"x").unwrap();
        }
        assert_eq!(super::snapshot_problem(&avd), None);
        std::fs::write(snap.join("ram.img.dirty"), b"1").unwrap();
        assert!(super::snapshot_problem(&avd).is_some(), "session ended without saving");
        std::fs::remove_file(snap.join("ram.img.dirty")).unwrap();
        std::fs::write(avd.join(super::SAVING_MARKER), b"").unwrap();
        assert!(super::snapshot_problem(&avd).is_some(), "save was cut short");
        std::fs::remove_file(avd.join(super::SAVING_MARKER)).unwrap();
        std::fs::remove_file(snap.join("snapshot.pb")).unwrap();
        assert!(super::snapshot_problem(&avd).is_some(), "incomplete save");
        assert!(super::discard_snapshot(&avd));
        assert!(!snap.exists());
        assert!(super::snapshot_problem(&avd).is_some(), "discarded: the next start is a full boot");
        let _ = std::fs::remove_dir_all(avd);
    }

    #[test]
    fn strips_only_numbered_display_keys() {
        let dir = std::env::temp_dir().join(format!("dp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.ini"),
            "hw.lcd.width=1080\nhw.display1.width = 1024\nhw.display3.flag=73\nhw.displayRegion.0.1.width=0\nhw.ramSize=4096\n",
        )
        .unwrap();
        assert!(super::canonicalize_avd_config(&dir).unwrap());
        let out = std::fs::read_to_string(dir.join("config.ini")).unwrap();
        assert_eq!(out, "hw.lcd.width=1080\nhw.displayRegion.0.1.width=0\nhw.ramSize=4096\n");
        assert!(!super::canonicalize_avd_config(&dir).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}
