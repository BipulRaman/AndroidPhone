//! VM lifecycle for the broker: attach to or hot-boot the Android VM, then prepare the guest.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::adb::Adb;
use crate::emu::{self, LaunchSpec, Vm};
use crate::state::State;
use crate::{info, paths, plan, probe, warn};

#[derive(Clone)]
pub struct Runtime {
    pub vm: Vm,
    pub adb: Adb,
    pub abis: Vec<String>,
    pub boot: Duration,
    /// This call started the VM (rather than attaching to one that was already running).
    pub fresh: bool,
}

pub fn launch_spec(state: &State) -> Result<LaunchSpec> {
    let rt = state.runtime.clone().context("No Android runtime is set up yet. Run `droidport setup` first.")?;
    let profile = state.profile.clone().unwrap_or_else(|| plan::profile_for(&probe::probe()));
    Ok(LaunchSpec {
        sdk_root: rt.sdk_root,
        avd: paths::AVD_NAME.into(),
        gpu: profile.gpu,
        memory_mb: profile.memory_mb,
        cores: profile.cores,
        cold_boot: state.wipe_pending,
        audio: true,
        webcam: state.settings.pc_camera_mic.then(|| "webcam0".to_string()),
        host_mic: state.settings.pc_camera_mic,
        qt_hidden: true,
        extra: if state.wipe_pending { vec!["-wipe-data".into()] } else { vec![] },
    })
}

/// Attaches to a running VM or starts one (hot boot from the quickboot snapshot when possible).
///
/// Self-healing: if Android reports "booted" but its adb endpoint stays unreachable (seen after a
/// quickboot restore that came back with a hung System UI), the VM is terminated without saving,
/// the quickboot snapshot is discarded, and Android is started once more with a full boot from
/// the current disks (which keeps everything Android had written back before it hung).
pub async fn ensure(state: &State, mut progress: impl FnMut(String)) -> Result<Runtime> {
    let t0 = Instant::now();
    let mut repairing = false;
    let mut fresh = false;
    loop {
        let disc = match emu::discover(paths::AVD_NAME) {
            Some(d) => d,
            None => {
                progress(if repairing {
                    "Restarting Android with a full boot (about a minute)…".into()
                } else if state.wipe_pending {
                    "Preparing a fresh Android (a few minutes)…".into()
                } else {
                    "Starting Android…".into()
                });
                let mut spec = launch_spec(state)?;
                spec.cold_boot |= repairing;
                fresh = true;
                tokio::task::spawn_blocking(move || emu::spawn(&spec)).await??
            }
        };
        let vm = Vm::attach(disc.clone()).await?;
        let mut last = 0;
        loop {
            if vm.booted().await {
                break;
            }
            let s = t0.elapsed().as_secs();
            if s > 900 {
                bail!("Android did not finish booting; see {}", paths::logs_dir().join("emulator.log").display());
            }
            if s != last && s % 2 == 0 {
                progress(format!("Booting Android… {s}s"));
                last = s;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let t_boot = t0.elapsed();
        let adb = match connect_adb(disc.adb_port).await {
            Ok(a) => a,
            Err(e) if !repairing => {
                warn!("Android booted but is unreachable ({e:#}); restarting it with a full boot");
                progress("Android stopped responding; restarting it…".into());
                terminate(&vm).await;
                discard_quickboot_snapshot();
                repairing = true;
                continue;
            }
            Err(e) => return Err(e).context("Android is not reachable even after a full restart"),
        };
        if !wait_window_healthy(&adb).await {
            if !repairing {
                warn!("Android booted but its window service is unresponsive; restarting it with a full boot");
                progress("Android stopped responding; restarting it…".into());
                terminate(&vm).await;
                discard_quickboot_snapshot();
                repairing = true;
                continue;
            }
            warn!("Android window service did not respond after a full restart");
        }
        post_boot(&adb).await;
        let abis = adb
            .sh("getprop ro.product.cpu.abilist")
            .await
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        info!(
            "VM ready in {:?} (booted/restored at {:?}; pid {}, grpc {}, adb {}{})",
            t0.elapsed(),
            t_boot,
            disc.pid,
            disc.grpc_port,
            disc.adb_port,
            if repairing { "; after repair" } else { "" }
        );
        return Ok(Runtime { vm, adb, abis, boot: t0.elapsed(), fresh });
    }
}

/// Stops the VM immediately, without saving its state.
pub async fn terminate(vm: &Vm) {
    use crate::pb::ctl::vm_run_state::RunState;
    let _ = tokio::time::timeout(Duration::from_secs(2), vm.set_run_state(RunState::Terminate)).await;
    let pid = vm.disc.pid;
    let exited = tokio::task::spawn_blocking(move || crate::win::wait_exit(pid, Duration::from_secs(5))).await;
    if !exited.unwrap_or(false) {
        crate::win::kill_process(pid);
        let _ = tokio::task::spawn_blocking(move || crate::win::wait_exit(pid, Duration::from_secs(5))).await;
    }
    let _ = std::fs::remove_file(emu::discovery_dir().join(format!("pid_{pid}.ini")));
}

pub fn discard_quickboot_snapshot() {
    let dir = emu::avd_dir(paths::AVD_NAME);
    let existed = dir.join("snapshots").join("default_boot").exists();
    if emu::discard_snapshot(&dir) && existed {
        info!("discarded quickboot snapshot in {}", dir.display());
    }
}

/// Whether a running VM's adb endpoint answers (quick health check).
pub async fn adb_healthy(port: u16) -> bool {
    tokio::time::timeout(Duration::from_secs(3), Adb::connect(port)).await.is_ok_and(|r| r.is_ok())
}

/// Whether Android's WindowManager service answers (catches a wedged or dead `system_server`
/// even while `adbd` stays connected).
pub async fn window_healthy(adb: &Adb) -> bool {
    tokio::time::timeout(Duration::from_secs(6), adb.sh("wm size -d 0"))
        .await
        .is_ok_and(|r| r.is_ok_and(|out| out.contains("Physical size:") || out.contains("Override size:")))
}

async fn wait_window_healthy(adb: &Adb) -> bool {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if window_healthy(adb).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn connect_adb(port: u16) -> Result<Adb> {
    // One overall deadline: adbd can lag a few seconds behind "boot completed", but a hung guest
    // accepts the TCP connection and never answers the handshake, so attempts must be bounded.
    const DEADLINE: Duration = Duration::from_secs(20);
    let start = Instant::now();
    let mut last = None;
    loop {
        let remaining = DEADLINE.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining.min(Duration::from_secs(6)), Adb::connect(port)).await {
            Ok(Ok(a)) => return Ok(a),
            Ok(Err(e)) => last = Some(e),
            Err(_) => last = Some(anyhow::anyhow!("adb handshake timed out")),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("adb did not respond"))).context("connecting to Android (adb)")
}

/// Guest preparation. Everything here survives in the quickboot snapshot, so it runs once per
/// guest lifetime (marked by a property; bump its value when the script changes) as a single
/// shell invocation instead of one Java process per command on every start.
async fn post_boot(adb: &Adb) {
    const MARK: &str = "debug.droidport.prepared";
    const VERSION: &str = "7";
    if adb.sh(&format!("getprop {MARK}")).await.map(|v| v.trim() == VERSION).unwrap_or(false) {
        return;
    }
    let script = [
        // Normally started by the emulator through a host adb server, which Droidport never runs.
        "am broadcast -a com.android.emulator.multidisplay.START -n com.android.emulator.multidisplay/.MultiDisplayServiceReceiver --user 0",
        // Let every app resize to its window instead of letterboxing.
        "settings put global force_resizable_activities 1",
        // Physical keyboard present: keep the on-screen keyboard out of app windows.
        "settings put secure show_ime_with_hard_keyboard 0",
        "svc power stayon true",
        // Keep Display 0 locked to the orientation Droidport chose (no sensor auto-rotation, and
        // apps that demand landscape are letterboxed instead of turning the screen sideways).
        "settings put system accelerometer_rotation 0",
        "wm set-ignore-orientation-request true",
        "wm fixed-to-user-rotation -d 0 enabled",
        // Open the phone on its home screen rather than the swipe-up lock screen.
        "wm dismiss-keyguard",
        &format!("setprop {MARK} {VERSION}"),
    ]
    .join(" >/dev/null 2>&1; ");
    if let Err(e) = adb.sh(&script).await {
        crate::warn!("post-boot: {e:#}");
    }
    // In the background: it waits for Android to settle and must not delay the phone turning on.
    let adb = adb.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        allow_home_rotation(&adb).await;
    });
}

const HOME_ROTATION_MARK: &str = "/data/local/tmp/.droidport-home-rotation";

/// Lets the home screen turn with the phone (the Pixel launcher's "Landscape mode", formerly
/// "Allow home screen rotation"): phone launchers default to portrait-only, which a landscape
/// phone letterboxes into a narrow column. Done once per Android (a marker keeps a later choice
/// made in the launcher's settings): directly in the launcher's preferences where root is
/// available, otherwise by flipping the switch in its settings screen as a person would.
async fn allow_home_rotation(adb: &Adb) {
    let done = || async { adb.sh(&format!("[ -e {HOME_ROTATION_MARK} ] && echo done")).await.unwrap_or_default().contains("done") };
    if done().await {
        return;
    }
    let _ = adb.sh(&format!("{HOME_ROTATION} >/dev/null 2>&1")).await;
    if done().await {
        return;
    }
    let home = adb
        .sh("cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME | tail -n 1")
        .await
        .unwrap_or_default();
    let Some(pkg) = home.trim().split('/').next().filter(|p| p.contains('.')) else { return };
    let open = format!("am start --display 0 -a android.intent.action.APPLICATION_PREFERENCES -p {pkg} -f 0x10000000 2>&1");
    let mut showing = false;
    for _ in 0..6 {
        if !showing && adb.sh(&open).await.is_ok_and(|o| o.contains("Error")) {
            return; // this launcher has no settings screen
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let dump = "uiautomator dump /data/local/tmp/.droidport-ui.xml >/dev/null 2>&1; cat /data/local/tmp/.droidport-ui.xml; rm -f /data/local/tmp/.droidport-ui.xml";
        let xml = adb.sh(dump).await.unwrap_or_default();
        // A list of settings from the launcher (its home screen has no such titles). Right after
        // a start the dump can fail or show something else: open the settings again.
        showing = xml.contains(&format!("package=\"{pkg}\"")) && xml.contains("resource-id=\"android:id/title\"");
        if !showing {
            continue;
        }
        if let Some((x, y, on)) = rotation_switch(&xml) {
            if !on {
                let _ = adb.sh(&format!("input -d 0 tap {x} {y}")).await;
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            let _ = adb.sh(&format!("touch {HOME_ROTATION_MARK}")).await;
            crate::info!("home screen may now turn with the phone");
            let _ = adb.sh("input -d 0 keyevent 3").await;
            return;
        }
        // Not on screen yet: scroll the settings list (sized from the dump's root).
        let (w, h) = dump_screen(&xml).unwrap_or((1080, 1920));
        let _ = adb.sh(&format!("input -d 0 swipe {} {} {} {} 300", w / 2, h * 3 / 4, w / 2, h / 4)).await;
    }
    if showing {
        // We inspected the launcher's settings screen and it had no rotation toggle; record it
        // so future boots don't keep opening settings on top of the user.
        let _ = adb.sh(&format!("touch {HOME_ROTATION_MARK}")).await;
    }
    crate::warn!("launcher settings: no landscape / rotation switch found");
    let _ = adb.sh("input -d 0 keyevent 3").await;
}

/// The launcher's "Landscape mode" (or "Allow home screen rotation") switch in a uiautomator
/// dump: its centre, and whether it is on.
fn rotation_switch(xml: &str) -> Option<(i32, i32, bool)> {
    let doc = roxmltree::Document::parse(xml.get(xml.find('<')?..)?).ok()?;
    let nodes: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("node")).collect();
    let title = nodes.iter().find(|n| {
        let text = n.attribute("text").unwrap_or("").to_lowercase();
        n.attribute("resource-id") == Some("android:id/title") && (text.contains("landscape") || text.contains("rotation"))
    })?;
    let (_, top, _, bottom) = node_bounds(title)?;
    let row = (top + bottom) / 2;
    nodes
        .iter()
        .filter(|n| n.attribute("resource-id") == Some("android:id/switch_widget") || n.attribute("class") == Some("android.widget.Switch"))
        .filter_map(|n| {
            let (l, t, r, b) = node_bounds(n)?;
            Some(((l + r) / 2, (t + b) / 2, n.attribute("checked") == Some("true")))
        })
        .filter(|(_, y, _)| (y - row).abs() < 120)
        .min_by_key(|(_, y, _)| (y - row).abs())
}

/// A uiautomator node's `[l,t][r,b]` bounds.
fn node_bounds(n: &roxmltree::Node) -> Option<(i32, i32, i32, i32)> {
    let v: Vec<i32> = n.attribute("bounds")?.split(|c: char| !c.is_ascii_digit()).filter_map(|s| s.parse().ok()).collect();
    (v.len() == 4).then(|| (v[0], v[1], v[2], v[3]))
}

/// The screen size a uiautomator dump describes (its outermost node).
fn dump_screen(xml: &str) -> Option<(i32, i32)> {
    let doc = roxmltree::Document::parse(xml.get(xml.find('<')?..)?).ok()?;
    let (l, t, r, b) = node_bounds(&doc.descendants().find(|n| n.has_tag_name("node"))?)?;
    Some((r - l, b - t))
}

#[cfg(test)]
mod tests {
    use super::{dump_screen, rotation_switch};

    #[test]
    fn finds_the_launchers_landscape_switch() {
        // Trimmed from the Pixel launcher's settings on Android 17.
        let xml = r#"UI hierchary dumped to: /data/local/tmp/x.xml
<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0">
<node index="0" text="" resource-id="" class="android.widget.FrameLayout" checked="false" bounds="[0,0][1080,1920]">
<node index="1" text="Swipe to access Google app" resource-id="android:id/title" checked="false" bounds="[48,952][550,1006]" />
<node index="2" text="" resource-id="android:id/switch_widget" class="android.widget.Switch" checked="true" bounds="[936,970][1048,1026]" />
<node index="3" text="Landscape mode" resource-id="android:id/title" checked="false" bounds="[48,1765][356,1819]" />
<node index="4" text="Set home screen into landscape mode" resource-id="android:id/summary" checked="false" bounds="[48,1819][525,1857]" />
<node index="5" text="" resource-id="android:id/switch_widget" class="android.widget.Switch" checked="false" bounds="[936,1783][1048,1839]" />
</node></hierarchy>"#;
        assert_eq!(rotation_switch(xml), Some((992, 1811, false)));
        assert_eq!(dump_screen(xml), Some((1080, 1920)));
        assert_eq!(rotation_switch(&xml.replace("Landscape mode", "Notification dots")), None);
    }
}

/// Root variant of `allow_home_rotation`: writes the launcher's `pref_allowRotation` (where `su`
/// exists). Prints `changed` when it restarted the launcher.
pub(super) const HOME_ROTATION: &str = concat!(
    "su 0 sh -c '",
    "m=/data/local/tmp/.droidport-home-rotation; [ -e $m ] && exit 0; ",
    "p=$(cmd package resolve-activity --brief -a android.intent.action.MAIN -c android.intent.category.HOME | tail -n 1); ",
    "p=${p%%/*}; f=/data/data/$p/shared_prefs/com.android.launcher3.prefs.xml; [ -f $f ] || exit 0; ",
    r#"if grep -q "pref_allowRotation\" value=\"true\"" $f; then touch $m; exit 0; fi; "#,
    "t=/data/local/tmp/.droidport-launcher.xml; ",
    r#"if grep -q pref_allowRotation $f; then sed "s/\"pref_allowRotation\" value=\"false\"/\"pref_allowRotation\" value=\"true\"/" $f > $t; "#,
    r#"else sed "s#</map>#<boolean name=\"pref_allowRotation\" value=\"true\" /></map>#" $f > $t; fi; "#,
    // Written in place to keep the file's owner and SELinux label; the launcher keeps its
    // preferences in memory, so it is restarted to read the change.
    "[ -s $t ] && cat $t > $f && touch $m && am force-stop $p && echo changed; rm -f $t'",
);
