//! Data-safety harness for VM lifecycle paths (hibernate, hot boot, repair restarts).
//!
//! Runs against a throwaway home: set DROIDPORT_HOME to a folder with `sdk\` and an AVD named by
//! DP_AVD (default "dptest2"). Each experiment:
//!   1. boots (hot when possible), removes the test app, writes marker A, waits for the guest to
//!      write back, and hibernates  -> "data that existed long before the incident"
//!   2. hot boots, installs the test APK, writes marker B, waits, writes marker C (unflushed)
//!   3. stops the VM using the strategy under test
//!   4. starts it the way Droidport would and reports which of app / A / B / C survived
//!
//! Usage: lifecycle_datasafety <apk> <strategy> | stop
//!   strategies: terminate-discard (the repair path), terminate-keep, terminate-hot, kill-hot
//!   (crash / Windows shutdown, then a normal start), kill-mid-save, shutdown, reboot

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use droidport::adb::Adb;
use droidport::emu::{self, LaunchSpec, Vm};
use droidport::host::vm;
use droidport::paths;

static PKG: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn pkg() -> &'static str {
    PKG.get().map(String::as_str).unwrap_or_default()
}

fn avd() -> String {
    std::env::var("DP_AVD").unwrap_or_else(|_| "dptest2".into())
}

fn spec(cold: bool) -> LaunchSpec {
    LaunchSpec {
        sdk_root: paths::root().join("sdk"),
        avd: avd(),
        gpu: "host".into(),
        memory_mb: 2048,
        cores: 2,
        cold_boot: cold,
        audio: false,
        webcam: None,
        host_mic: false,
        qt_hidden: true,
        extra: std::env::var("DP_EXTRA").map(|v| v.split_whitespace().map(str::to_string).collect()).unwrap_or_default(),
    }
}

fn keep_log(label: &str) {
    let src = paths::logs_dir().join("emulator.log");
    let _ = std::fs::copy(&src, paths::logs_dir().join(format!("emulator-{label}.log")));
}

async fn connect(port: u16) -> Result<Adb> {
    let t0 = Instant::now();
    loop {
        match tokio::time::timeout(Duration::from_secs(6), Adb::connect(port)).await {
            Ok(Ok(a)) => return Ok(a),
            _ if t0.elapsed() > Duration::from_secs(120) => bail!("adb unreachable"),
            _ => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

async fn boot(cold: bool, label: &str) -> Result<(Vm, Adb)> {
    let t0 = Instant::now();
    let s = spec(cold);
    let disc = match emu::discover(&s.avd) {
        Some(d) => d,
        None => tokio::task::spawn_blocking(move || emu::spawn(&s)).await??,
    };
    let vm = Vm::attach(disc.clone()).await?;
    vm.wait_booted(Duration::from_secs(900)).await?;
    let booted = t0.elapsed();
    let adb = connect(disc.adb_port).await?;
    let up = adb.sh("cat /proc/uptime").await.unwrap_or_default();
    println!("[{label}] cold={cold}: booted after {booted:.1?}, adb after {:.1?}, guest uptime {up}", t0.elapsed());
    keep_log(label);
    Ok((vm, adb))
}

async fn report(adb: &Adb, label: &str, nonce: &str) -> Result<()> {
    let script = format!(
        "p=$(pm path {} 2>/dev/null | head -1); echo app=${{p:-MISSING}}; \
         for m in mA mB mC; do v=$(cat /data/local/tmp/$m 2>/dev/null); \
         if [ \"$v\" = \"$m-{nonce}\" ]; then echo $m=ok; else echo $m=LOST\"(${{v:-none}})\"; fi; done; \
         echo fs_errors=$(su 0 dmesg 2>/dev/null | grep -ciE 'EXT4-fs error|EXT4-fs warning|I/O error|orphan')",
        pkg()
    );
    println!("[{label}] {}", adb.shell(&script).await?.text().trim().replace('\n', "  "));
    Ok(())
}

async fn install(adb: &Adb, apk: &Path) -> Result<()> {
    let _ = adb.sh(&format!("pm uninstall {}", pkg())).await;
    let size = std::fs::metadata(apk)?.len();
    let out = adb
        .exec_stream(&format!("cmd package install -r -t -S {size}"), std::fs::File::open(apk)?, |_| {})
        .await?;
    println!("[install] {}", String::from_utf8_lossy(&out).trim());
    Ok(())
}

fn snapshot_dir() -> PathBuf {
    paths::avd_home().join(format!("{}.avd", avd())).join("snapshots").join("default_boot")
}

async fn experiment(apk: &Path, strategy: &str) -> Result<()> {
    let nonce = format!("{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs());
    println!("== strategy {strategy}, nonce {nonce}");

    let (vm, adb) = boot(false, "1-prepare").await?;
    let _ = adb.sh(&format!("pm uninstall {}", pkg())).await;
    adb.sh(&format!("rm -f /data/local/tmp/m?; echo mA-{nonce} > /data/local/tmp/mA")).await?;
    println!("[1-prepare] waiting 40s for guest write-back");
    tokio::time::sleep(Duration::from_secs(40)).await;
    println!("[1-prepare] hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
    drop(adb);

    // The app is installed after the resume: the "install, then Windows shuts down / the
    // emulator crashes before the next save" case.
    let (vm, adb) = boot(false, "2-hot").await?;
    report(&adb, "2-hot", &nonce).await?;
    install(&adb, apk).await?;
    adb.sh(&format!("echo mB-{nonce} > /data/local/tmp/mB")).await?;
    println!("[2-hot] waiting 40s for guest write-back");
    tokio::time::sleep(Duration::from_secs(40)).await;
    adb.sh(&format!("echo mC-{nonce} > /data/local/tmp/mC")).await?;

    let t = Instant::now();
    match strategy {
        "terminate-discard" => {
            vm::terminate(&vm).await;
            std::fs::remove_dir_all(snapshot_dir()).ok();
        }
        "terminate-keep" | "terminate-hot" => vm::terminate(&vm).await,
        // Hard kill without any gRPC call: Windows shutdown/log-off, crash, Task Manager.
        "kill-hot" => {
            droidport::win::kill_process(vm.disc.pid);
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = std::fs::remove_file(emu::discovery_dir().join(format!("pid_{}.ini", vm.disc.pid)));
        }
        // Killed while saving (Windows ran out of patience, power loss during hibernation).
        // hibernate() removes the app displays, waits 1 s, then asks for the save.
        "kill-mid-save" => {
            let delay: u64 = std::env::var("DP_KILL_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
            let v2 = vm.clone();
            let save = tokio::spawn(async move { v2.hibernate(Duration::from_secs(180)).await });
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let alive = droidport::win::process_alive(vm.disc.pid);
            droidport::win::kill_process(vm.disc.pid);
            println!("[3-stop] killed at {delay} ms (emulator was {}running)", if alive { "" } else { "NOT " });
            println!("[3-stop] hibernate returned {:?}", save.await?.map(|d| format!("{d:.1?}")));
            let _ = std::fs::remove_file(emu::discovery_dir().join(format!("pid_{}.ini", vm.disc.pid)));
        }
        "shutdown" => {
            vm.hibernate(Duration::from_secs(180)).await?;
        }
        "reboot" => {
            // Guest-initiated clean reboot (syncs and unmounts /data).
            let _ = adb.shell("svc power reboot droidport-repair || reboot").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(300) {
                if vm.booted().await && Adb::connect(vm.disc.adb_port).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            println!("[3-stop] guest rebooted in {:.1?}", t0.elapsed());
        }
        _ => bail!("unknown strategy {strategy}"),
    }
    println!("[3-stop] {strategy} took {:.1?}", t.elapsed());
    drop(adb);

    let cold = !matches!(strategy, "reboot" | "terminate-hot" | "kill-hot" | "kill-mid-save");
    let snap = snapshot_dir();
    println!(
        "[3-stop] snapshot: verdict={:?} files={:?}",
        emu::snapshot_problem(&emu::avd_dir(&avd())),
        std::fs::read_dir(&snap)
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>())
            .unwrap_or_default()
    );
    let (vm, adb) = boot(cold, "4-after").await?;
    report(&adb, "4-after", &nonce).await?;
    println!("[5-park] hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
    Ok(())
}

/// Grows /data in place: enlarge the virtual disk while the VM is off, then the filesystem.
async fn grow_data2(gb: u32) -> Result<()> {
    const PROBE: &str = "df -k /data | tail -1";
    let (vm, adb) = boot(false, "h1").await?;
    adb.sh("echo mH-$(date +%s) > /data/local/tmp/mH; sync").await?;
    let marker = adb.sh("cat /data/local/tmp/mH").await?;
    println!("[h1] {}  marker={marker}", adb.sh(PROBE).await?);
    println!("[h1] hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
    drop(adb);
    let dir = emu::avd_dir(&avd());
    let qemu_img = paths::root().join("sdk").join("emulator").join("qemu-img.exe");
    let img = dir.join("userdata-qemu.img.qcow2");
    for args in [
        vec!["snapshot".to_string(), "-d".into(), "default_boot".into(), img.display().to_string()],
        vec!["resize".into(), img.display().to_string(), format!("{gb}G")],
    ] {
        let out = std::process::Command::new(&qemu_img).args(&args).output()?;
        println!("[h1] qemu-img {}: {} {}", args[0], String::from_utf8_lossy(&out.stdout).trim(), String::from_utf8_lossy(&out.stderr).trim());
    }
    let cfg = dir.join("config.ini");
    let text = std::fs::read_to_string(&cfg)?;
    let new: Vec<String> = text
        .lines()
        .map(|l| if l.starts_with("disk.dataPartition.size") { format!("disk.dataPartition.size={gb}G") } else { l.to_string() })
        .collect();
    std::fs::write(&cfg, new.join("\n") + "\n")?;
    emu::discard_snapshot(&dir);
    let (vm, adb) = boot(true, "h2").await?;
    println!("[h2] after boot: {}", adb.sh(PROBE).await?);
    let dev = adb.sh("df /data | tail -1 | cut -d' ' -f1").await?;
    println!(
        "[h2] sizes: {}",
        adb.sh(&format!("su 0 sh -c 'blockdev --getsize64 {dev}; for d in /dev/block/vd?; do echo $d $(blockdev --getsize64 $d); done' | tr '\\n' ' '")).await?
    );
    println!("[h2] resize2fs: {}", adb.shell(&format!("su 0 resize2fs {dev} 2>&1")).await?.text().trim().replace('\n', " | "));
    let kept = adb.sh("cat /data/local/tmp/mH").await.unwrap_or_default() == marker;
    println!("[h2] now: {}  marker kept={kept}", adb.sh(PROBE).await?);
    println!("[h2] hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
    Ok(())
}

/// Does raising disk.dataPartition.size grow Android's /data in place, keeping its files?
async fn grow_data(gb: u32) -> Result<()> {
    const PROBE: &str = "df -k /data | tail -1; ls /system/bin/resize2fs /system/bin/e2fsck 2>&1 | tr '\\n' ' '";
    let (vm, adb) = boot(false, "g1").await?;
    adb.sh("echo mG-$(date +%s) > /data/local/tmp/mG; sync").await?;
    let marker = adb.sh("cat /data/local/tmp/mG").await?;
    println!("[g1] {}  marker={marker}", adb.sh(PROBE).await?);
    println!("[g1] hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
    drop(adb);
    let cfg = emu::avd_dir(&avd()).join("config.ini");
    let text = std::fs::read_to_string(&cfg)?;
    let new: Vec<String> = text
        .lines()
        .map(|l| if l.starts_with("disk.dataPartition.size") { format!("disk.dataPartition.size={gb}G") } else { l.to_string() })
        .collect();
    std::fs::write(&cfg, new.join("\n") + "\n")?;
    emu::discard_snapshot(&emu::avd_dir(&avd()));
    let (vm, adb) = boot(true, "g2").await?;
    let kept = adb.sh("cat /data/local/tmp/mG").await.unwrap_or_default() == marker;
    println!("[g2] {}  marker kept={kept}", adb.sh(PROBE).await?);
    println!("[g2] hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("DROIDPORT_HOME").is_err() {
        bail!("set DROIDPORT_HOME to a throwaway folder");
    }
    paths::ensure_dirs()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("stop") {
        if let Some(d) = emu::discover(&avd()) {
            vm::terminate(&Vm::attach(d).await?).await;
        }
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("grow-data") {
        let gb: u32 = args.get(1).and_then(|v| v.parse().ok()).context("usage: grow-data <GB>")?;
        return grow_data(gb).await;
    }
    if args.first().map(String::as_str) == Some("grow-data2") {
        let gb: u32 = args.get(1).and_then(|v| v.parse().ok()).context("usage: grow-data2 <GB>")?;
        return grow_data2(gb).await;
    }
    if args.first().map(String::as_str) == Some("sh") {
        let (vm, adb) = boot(false, "sh").await?;
        for cmd in &args[1..] {
            let out = adb.shell(cmd).await?;
            println!("$ {cmd}\n{}{}", out.text(), String::from_utf8_lossy(&out.stderr));
        }
        println!("hibernated in {:.1?}", vm.hibernate(Duration::from_secs(180)).await?);
        return Ok(());
    }
    let apk = PathBuf::from(args.first().context("usage: <apk> <strategy>")?);
    let strategy = args.get(1).context("usage: <apk> <strategy>")?;
    let _ = PKG.set(droidport::apk::inspect(&apk, false)?.0.package);
    experiment(&apk, strategy).await
}
