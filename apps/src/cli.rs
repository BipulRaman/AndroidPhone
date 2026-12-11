//! `droidport` command-line interface.

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::ipc::{self, Event, Request};
use crate::plan::{self, Backend, Severity, Store};
use crate::state::State;
use crate::{emu, paths, probe, sdk};

const USAGE: &str = "\
Droidport — run Android apps as native Windows apps

USAGE:
  droidport doctor [--json]            Check this PC and show the plan
  droidport setup [options]            One-time setup of the Android runtime
      --store play|open                Google Play image (default) or open (no Play Store)
      --android <level>                Android version to download, e.g. 37.0 (default: newest)
      --accept-licenses                Accept the Android SDK License non-interactively
      --enable-hypervisor              Enable Windows Hypervisor Platform (UAC, then reboot)
      --no-associate                   Don't add \"Install with Droidport\" for .apk files
  droidport android [latest|<level>] [--store play|open] [--yes]
                                       Show the phone's Android, or change it (a fresh phone; the
                                       old one is kept as a backup folder)
  droidport install <file.apk|.apks|.xapk|.apkm> [--no-launch]
  droidport phone [open|on|off|portrait|landscape|rotate]
                                       The phone window; turn the phone on/off or sideways
  droidport config [--ram <GB>] [--cores <N>] [--storage <GB>] [--camera-mic on|off] [--clipboard on|off] [--yes]
                                       Phone memory, processors, storage, camera, clipboard (no options: show)
  droidport manage                     Open the Android apps manager window
  droidport launch <package>           Open an installed app in its own window
  droidport uninstall <package>
  droidport list                       Apps integrated into Windows
  droidport sync                       Add Start Menu entries for apps installed inside Android
  droidport status                     VM and window status
  droidport hibernate                  Turn the phone off: save Android to disk, free its memory
  droidport stop                       Hibernate and quit the background broker
  droidport inspect <file.apk>...      Show package info and extract the icon
  droidport shell <command...>         Run a shell command inside Android
  droidport relink                     Re-create shortcuts for the current Droidport binaries
  droidport unregister                 Remove all Droidport shortcuts and registry entries
";

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn positional(args: &[String]) -> Vec<&String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if matches!(a.as_str(), "--store" | "--api" | "--android") {
            skip = true;
            continue;
        }
        if !a.starts_with("--") {
            out.push(a);
        }
    }
    out
}

pub async fn main(args: Vec<String>) -> Result<()> {
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    match cmd {
        "doctor" => doctor(flag(rest, "--json")),
        "setup" => setup(rest).await,
        "install" => {
            let file = positional(rest).first().map(|s| s.to_string()).context("usage: droidport install <file>")?;
            let path = std::fs::canonicalize(&file).with_context(|| format!("{file} not found"))?;
            let res = broker_call(Request::Install { path: path.display().to_string(), launch: !flag(rest, "--no-launch") }).await?;
            println!("Installed {} {} ({})", res["label"].as_str().unwrap_or(""), res["version"].as_str().unwrap_or(""), res["package"].as_str().unwrap_or(""));
            Ok(())
        }
        "launch" | "open" | "run" => {
            let pkg = positional(rest).first().map(|s| s.to_string()).context("usage: droidport launch <package>")?;
            broker_call(Request::Launch { package: resolve_package(&pkg) }).await.map(|_| ())
        }
        "manage" | "ui" => broker_call(Request::Manage).await.map(|_| ()),
        "phone" => {
            let action = positional(rest).first().map(|s| s.to_string()).unwrap_or_default();
            if !["", "open", "on", "off", "portrait", "landscape", "rotate"].contains(&action.as_str()) {
                bail!("usage: droidport phone [open|on|off|portrait|landscape|rotate]");
            }
            let r = broker_call(Request::Phone { action: action.clone() }).await?;
            match action.as_str() {
                "on" => println!("Android phone is on ({:.1} s).", r["seconds"].as_f64().unwrap_or(0.0)),
                "off" => println!("Android phone is off (saved in {:.1} s).", r["seconds"].as_f64().unwrap_or(0.0)),
                "portrait" | "landscape" | "rotate" => {
                    let turns = r["turns"].as_u64().unwrap_or(0);
                    println!("Android phone is {}.", if turns % 2 == 1 { "landscape" } else { "portrait" });
                }
                _ => {}
            }
            Ok(())
        }
        "config" | "settings" => config(rest).await,
        "android" => android(rest).await,
        "uninstall" | "remove" => {
            let pkg = positional(rest).first().map(|s| s.to_string()).context("usage: droidport uninstall <package>")?;
            broker_call(Request::Uninstall { package: resolve_package(&pkg) }).await?;
            println!("Uninstalled {pkg}");
            Ok(())
        }
        "list" | "ls" => {
            let st = State::load();
            if st.apps.is_empty() {
                println!("No Android apps integrated yet. Install one with `droidport install <file.apk>`.");
            }
            for a in st.apps.values() {
                println!("{:<32} {:<44} {}", a.label, a.package, a.version);
            }
            Ok(())
        }
        "sync" => {
            let r = broker_call(Request::Sync).await?;
            let added: Vec<String> = serde_json::from_value(r["added"].clone()).unwrap_or_default();
            if added.is_empty() {
                println!("Start Menu is up to date.");
            } else {
                println!("Added to Start Menu: {}", added.join(", "));
            }
            Ok(())
        }
        "status" => {
            if !ipc::broker_running().await {
                let vm = emu::discover(paths::AVD_NAME);
                println!("Broker: not running. VM: {}", if vm.is_some() { "running (unmanaged)" } else { "hibernated / off" });
                return Ok(());
            }
            let r = ipc::call(&Request::Status, |_| {}).await?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            Ok(())
        }
        "hibernate" => {
            if !ipc::broker_running().await {
                return hibernate_unmanaged().await;
            }
            let r = ipc::call(&Request::Hibernate, |_| {}).await?;
            println!("Android hibernated ({:.1} s).", r["seconds"].as_f64().unwrap_or(0.0));
            Ok(())
        }
        "stop" | "quit" => {
            if ipc::broker_running().await {
                ipc::call(&Request::Quit, |_| {}).await?;
                println!("Droidport stopped.");
            } else {
                hibernate_unmanaged().await?;
            }
            Ok(())
        }
        "inspect" => inspect(&positional(rest)),
        "shell" => {
            let command = rest.join(" ");
            let r = broker_call(Request::Shell { command }).await?;
            print!("{}", r["stdout"].as_str().unwrap_or(""));
            eprint!("{}", r["stderr"].as_str().unwrap_or(""));
            Ok(())
        }
        "unregister" => {
            let st = State::load();
            for a in st.apps.values() {
                crate::shell::remove(a);
            }
            crate::shell::unregister_file_types();
            crate::shell::remove_tool_shortcuts();
            let _ = std::fs::remove_dir(crate::shell::start_menu_dir());
            println!("Removed {} shortcut(s) and Droidport's file associations.", st.apps.len());
            Ok(())
        }
        "relink" => {
            let st = State::load();
            for a in st.apps.values() {
                crate::shell::integrate(a)?;
            }
            crate::shell::register_file_types()?;
            crate::shell::ensure_phone_shortcut()?;
            println!("Re-created {} shortcut(s) for {}", st.apps.len() + 1, paths::gui_exe().display());
            Ok(())
        }
        "diag" => crate::diag::run(rest).await,
        "diag-frames" => crate::diag::frames(rest).await,
        "diag-apk" => crate::diag::apk(rest),
        "diag-icon" => crate::diag::apk_icon_trace(rest.first().context("apk")?),
        "diag-flicker" => crate::diag::flicker(rest),
        "diag-capture" => crate::diag::capture(rest),
        "diag-adb" => crate::diag::adb_probe(rest).await,
        "diag-adbkey" => crate::diag::adbkey_check(rest),
        "diag-vm" => crate::diag::vm_status().await,
        "diag-clip" => crate::diag::clip(rest).await,
        "diag-genkey" => {
            let dir = std::path::PathBuf::from(rest.first().context("usage: diag-genkey <dir>")?);
            println!("created: {}", crate::adb::auth::ensure_key(&dir)?);
            Ok(())
        }
        "diag-trusted" => crate::diag::trusted(rest).await,
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        "--version" | "-V" | "version" => {
            println!("droidport {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

/// Accepts a package name or an app label (case-insensitive) for convenience.
fn resolve_package(name: &str) -> String {
    if name.contains('.') {
        return name.to_string();
    }
    let st = State::load();
    st.apps
        .values()
        .find(|a| a.label.eq_ignore_ascii_case(name))
        .map(|a| a.package.clone())
        .unwrap_or_else(|| name.to_string())
}

/// `droidport config [--ram <GB>] [--cores <N>] [--storage <GB>] [--camera-mic on|off] [--yes]`
async fn config(args: &[String]) -> Result<()> {
    let num = |name: &str| -> Result<Option<f64>> {
        opt(args, name).map(|v| v.trim_end_matches(['G', 'g', 'B', 'b']).parse::<f64>().with_context(|| format!("{name} {v}"))).transpose()
    };
    let ram_mb = num("--ram")?.map(|gb| (gb * 1024.0).round() as u32);
    let cores = num("--cores")?.map(|c| c as u32);
    let data_gb = num("--storage")?.map(|g| g as u32);
    let camera_mic = match opt(args, "--camera-mic") {
        None => None,
        Some("on" | "yes" | "true") => Some(true),
        Some("off" | "no" | "false") => Some(false),
        Some(v) => bail!("--camera-mic {v}: use on or off"),
    };
    let clipboard = match opt(args, "--clipboard") {
        None => None,
        Some("on" | "yes" | "true") => Some(true),
        Some("off" | "no" | "false") => Some(false),
        Some(v) => bail!("--clipboard {v}: use on or off"),
    };
    if let Some(on) = clipboard {
        // Applies at once; the phone keeps running.
        broker_call(Request::Config { memory_mb: None, cores: None, data_gb: None, camera_mic: None, clipboard: Some(on) }).await?;
        println!("Clipboard sharing with Windows is {}.", if on { "on" } else { "off" });
        if ram_mb.is_none() && cores.is_none() && data_gb.is_none() && camera_mic.is_none() {
            return Ok(());
        }
    }
    let info = broker_call(Request::Config { memory_mb: None, cores: None, data_gb: None, camera_mic: None, clipboard: None }).await?;
    let cur: crate::plan::VmProfile = serde_json::from_value(info["current"].clone())?;
    let ch: crate::plan::ConfigChoices = serde_json::from_value(info["choices"].clone())?;
    if ram_mb.is_none() && cores.is_none() && data_gb.is_none() && camera_mic.is_none() {
        let gbs = |v: &[u32]| v.iter().map(|m| format!("{}", *m as f64 / 1024.0)).collect::<Vec<_>>().join(", ");
        let list = |v: &[u32]| v.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
        let used = info["used_mb"].as_u64().map(|mb| format!(", {:.1} GB used", mb as f64 / 1024.0)).unwrap_or_default();
        let on_off = |key: &str| if info[key].as_bool().unwrap_or(true) { "on " } else { "off" };
        println!("Memory:     {} GB    (choices: {} GB)", cur.memory_mb as f64 / 1024.0, gbs(&ch.memory_mb));
        println!("Processors: {}       (choices: {})", cur.cores, list(&ch.cores));
        println!("Storage:    {} GB   (choices: {} GB{used})", cur.data_gb, list(&ch.data_gb));
        println!("Camera/mic: {}      (this PC's webcam and microphone, when an app asks)", on_off("camera_mic"));
        println!("Clipboard:  {}      (copy on Windows, paste in Android, and the other way round)", on_off("clipboard"));
        println!("\nChange with: droidport config --ram <GB> --cores <N> --storage <GB> --camera-mic on|off --clipboard on|off");
        println!("Memory, processors and camera restart the phone; a new storage size resets it (add --yes to confirm).");
        return Ok(());
    }
    if data_gb.is_some_and(|d| d != cur.data_gb) && !flag(args, "--yes") {
        bail!(
            "changing storage from {} GB resets the phone: everything on it is erased (apps installed from files on \
             this PC are installed again). Add --yes to confirm.",
            cur.data_gb
        );
    }
    let r = broker_call(Request::Config { memory_mb: ram_mb, cores, data_gb, camera_mic, clipboard: None }).await?;
    if r["changed"].as_bool() == Some(false) {
        println!("Nothing to change.");
    } else if r["reset"].as_bool() == Some(true) {
        println!("Phone settings applied; the phone was reset and its apps are being installed again.");
    } else {
        println!("Phone settings applied.");
    }
    Ok(())
}

async fn broker_call(req: Request) -> Result<serde_json::Value> {
    ipc::ensure_broker().await?;
    let mut last = String::new();
    let r = ipc::call(&req, |ev| {
        if let Event::Progress { message, .. } = ev {
            if *message != last {
                eprint!("\r\x1b[2K{message}");
                let _ = std::io::stderr().flush();
                last = message.clone();
            }
        }
    })
    .await;
    if !last.is_empty() {
        eprint!("\r\x1b[2K");
    }
    r
}

async fn hibernate_unmanaged() -> Result<()> {
    match emu::discover(paths::AVD_NAME) {
        Some(d) => {
            let vm = emu::Vm::attach(d).await?;
            let t = vm.hibernate(Duration::from_secs(120)).await?;
            println!("Android hibernated ({:.1} s).", t.as_secs_f64());
        }
        None => println!("Android is not running."),
    }
    Ok(())
}

fn doctor(json: bool) -> Result<()> {
    let host = probe::probe();
    let st = State::load();
    let p = plan::plan(&host, st.store);
    if json {
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "host": host, "plan": p }))?);
        return Ok(());
    }
    let yes = |b: bool| if b { "yes" } else { "no" };
    println!("Droidport doctor\n");
    println!("  Windows        {} ({:?})", host.os_name, host.arch);
    println!("  CPU            {} logical processors; firmware virtualization: {}", host.logical_cpus, yes(host.virt_firmware));
    println!("  Memory         {:.1} GB total, {:.1} GB free", host.total_ram_mb as f64 / 1024.0, host.avail_ram_mb as f64 / 1024.0);
    println!("  Hypervisor     present: {}  WHPX: {}  AEHD: {}", yes(host.hypervisor_present), yes(host.whpx), yes(host.aehd));
    for g in &host.gpus {
        println!("  GPU            {} ({} MB){}", g.name, g.dedicated_mb, if g.software { " [software]" } else { "" });
    }
    println!("  Session        {}", if host.remote_session { "Remote Desktop" } else { "local console" });
    println!("  Disk free      {:.1} GB at {}", host.free_disk_mb as f64 / 1024.0, paths::root().display());
    for s in &host.sdks {
        println!(
            "  Android SDK    {}{} — emulator {}",
            s.root.display(),
            if s.owned { " (Droidport)" } else { " (shared, read-only)" },
            s.emulator_version.as_deref().unwrap_or("not installed")
        );
        for i in &s.images {
            println!(
                "                   android-{} {} {}{}",
                i.level,
                i.tag,
                i.abi,
                if i.native_bridge { "  [runs ARM64 apps via translation]" } else { "" }
            );
        }
    }
    println!("\nPlan");
    match p.backend {
        Backend::Vm => {
            println!("  Backend        Local Android VM (Android Emulator engine, {})", if host.whpx { "WHPX" } else { "AEHD" });
            println!("  VM profile     {} vCPU, {} MB RAM, GPU: {}, {} GB data", p.profile.cores, p.profile.memory_mb, p.profile.gpu, p.profile.data_gb);
            match &p.runtime {
                Some(r) => println!("  Runtime        android-{} {} {} from {}", r.api, r.tag, r.abi, r.sdk_root.display()),
                None => println!("  Runtime        not installed (setup will download it)"),
            }
        }
        Backend::Device => println!("  Backend        none — this PC can't run the Android VM yet (see notes below)"),
    }
    match &st.runtime {
        Some(r) => println!("  Configured     yes (android-{} {})", r.api, r.tag),
        None => println!("  Configured     no — run `droidport setup`"),
    }
    if !p.issues.is_empty() {
        println!();
        for i in &p.issues {
            let tag = match i.severity {
                Severity::Blocker => "BLOCKER",
                Severity::Warning => "warning",
                Severity::Info => "note",
            };
            println!("  [{tag}] {}", i.message);
            if let Some(f) = &i.fix {
                println!("          → {f}");
            }
        }
    }
    Ok(())
}

fn progress_bar(done: u64, total: u64, rate: f64) {
    let pct = if total == 0 { 100.0 } else { done as f64 * 100.0 / total as f64 };
    let filled = (pct / 4.0) as usize;
    eprint!(
        "\r  [{}{}] {:5.1}%  {} / {}  {}/s   ",
        "#".repeat(filled.min(25)),
        ".".repeat(25 - filled.min(25)),
        pct,
        sdk::human(done),
        sdk::human(total),
        sdk::human(rate as u64)
    );
    let _ = std::io::stderr().flush();
}

fn enable_hypervisor() -> Result<()> {
    println!("Enabling Windows Hypervisor Platform (approve the administrator prompt)…");
    if !crate::setup::enable_hypervisor_platform()? {
        bail!("Windows could not turn on Hypervisor Platform (if your organization manages this PC, IT may need to)");
    }
    println!("Windows Hypervisor Platform is on. Restart Windows, then run `droidport setup` again.");
    Ok(())
}

/// The license question for Google's components, on the console.
fn accept_on_console(cat: &sdk::Catalog, preaccepted: bool) -> Result<bool> {
    println!("  {} {}  ({})", cat.emulator.display, cat.emulator.version, sdk::human(cat.emulator.archive.size));
    println!("  {}, Android {} r{}  ({})", cat.image.display, cat.level, cat.image.version, sdk::human(cat.image.archive.size));
    if preaccepted {
        return Ok(true);
    }
    println!(
        "\nThese components are provided by Google under the Android Software Development Kit License\n\
         (https://developer.android.com/studio/terms). Do you accept the license? [y/N] "
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("y"))
}

/// Progress of `setup::prepare` / `download_runtime` on the console.
fn console_steps() -> impl FnMut(crate::setup::Step) {
    let mut unpacking = false;
    move |step| match step {
        crate::setup::Step::Status(s) => println!("{s}"),
        crate::setup::Step::Download { done, total, rate } => {
            progress_bar(done, total, rate);
            if done >= total && total > 0 && !unpacking {
                unpacking = true;
                eprintln!("\nUnpacking…");
            }
        }
    }
}

/// Downloads the emulator and an Android image for `store` (Android `level`, or the newest
/// released one) into Droidport's own SDK.
async fn download_runtime(store: Store, level: Option<&str>, accept_licenses: bool) -> Result<plan::Runtime> {
    let mut report = console_steps();
    crate::setup::download_runtime(store, level, |cat| accept_on_console(cat, accept_licenses), &mut report).await
}

/// `droidport android [latest|<level>] [--store play|open] [--yes]`: shows the phone's Android
/// and the newest available, or changes the phone to another Android. That is a fresh phone:
/// apps installed from files on this PC come back by themselves, data inside apps does not, and
/// the previous phone is kept as a backup folder.
async fn android(args: &[String]) -> Result<()> {
    let st = State::load();
    let current = st.runtime.clone().context("Android is not set up yet; run `droidport setup`")?;
    let store = match opt(args, "--store") {
        Some("open") => Store::Open,
        Some("play") => Store::Play,
        None => st.store,
        Some(o) => bail!("unknown store `{o}` (use play or open)"),
    };
    let target = positional(args).first().map(|s| s.to_string());
    println!("This phone: {}", current.describe());
    let level = match target.as_deref() {
        None => {
            match sdk::catalog(store, None).await {
                Ok(cat) => {
                    let api = probe::level_key(&cat.level).map_or(0, |k| k.0);
                    println!("Newest available: Android {} (API {}) {}", plan::android_version(api), cat.level, store_words(store));
                    println!("Change with: droidport android latest [--store play|open]");
                }
                Err(e) => println!("Could not check for newer Android: {e:#}"),
            }
            return Ok(());
        }
        Some("latest") => None,
        Some(l) => Some(l),
    };
    let cat = sdk::catalog(store, level).await?;
    let api = probe::level_key(&cat.level).map_or(0, |k| k.0);
    let wanted = format!("Android {} (API {}) {}", plan::android_version(api), cat.level, store_words(store));
    if current.tag == store.tag() && current.level == cat.level {
        println!("Already on {wanted}.");
        return Ok(());
    }
    let kept = st.apps.keys().filter(|p| paths::installers_dir().join(p).is_dir()).count();
    println!("\nChanging to {wanted}.");
    println!(
        "This starts a fresh Android. {} Data inside apps and sign-ins are not kept.\n\
         The current phone is kept as a backup folder until you delete it.",
        match kept {
            0 => "No apps installed from files on this PC need to come back.".to_string(),
            n => format!("The {n} app(s) installed from files on this PC are installed again automatically."),
        }
    );
    if !flag(args, "--yes") {
        print!("Continue? [y/N] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !line.trim().eq_ignore_ascii_case("y") {
            bail!("cancelled; nothing was changed");
        }
    }
    let runtime = download_runtime(store, Some(&cat.level), true).await?;

    if ipc::broker_running().await {
        println!("Turning the phone off…");
        let _ = ipc::call(&Request::Quit, |_| {}).await;
    }
    let t = Instant::now();
    while emu::discover(paths::AVD_NAME).is_some() {
        if t.elapsed() > Duration::from_secs(120) {
            bail!("Android is still running; turn the phone off and try again");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let avd_dir = paths::avd_home().join(format!("{}.avd", paths::AVD_NAME));
    if avd_dir.exists() {
        let name = format!("{}.avd.backup-android{}-{}", paths::AVD_NAME, plan::android_version(current.api), chrono_stamp());
        let backup = paths::avd_home().join(name);
        std::fs::rename(&avd_dir, &backup).with_context(|| format!("setting the current phone aside as {}", backup.display()))?;
        println!("The previous phone is kept in {}", backup.display());
    }
    let profile = st.profile.clone().unwrap_or_else(|| plan::profile_for(&probe::probe()));
    sdk::write_avd(&runtime, &profile)?;
    let mut st = State::load();
    st.runtime = Some(runtime.clone());
    st.store = store;
    st.wipe_pending = true;
    st.save()?;
    crate::info!("Android changed to {} (previous: {})", runtime.describe(), current.describe());

    println!("Starting {} for the first time (a few minutes)…", runtime.describe());
    let _ = broker_call(Request::Phone { action: "open".into() }).await;
    let r = broker_call(Request::Phone { action: "on".into() }).await?;
    println!("Android phone is on ({:.0} s): {}", r["seconds"].as_f64().unwrap_or(0.0), runtime.describe());
    if store == Store::Play {
        println!("Open Play Store on the phone and sign in with a Google account to install apps.");
    }
    Ok(())
}

fn store_words(store: Store) -> &'static str {
    if store == Store::Play { "with Google Play" } else { "without Google Play" }
}

/// Local date and time as `yyyymmdd-hhmm`, for backup folder names.
fn chrono_stamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}{:02}{:02}-{:02}{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
}

async fn setup(args: &[String]) -> Result<()> {
    if flag(args, "--enable-hypervisor") {
        return enable_hypervisor();
    }
    let t0 = Instant::now();
    paths::ensure_dirs()?;
    let explicit_store = opt(args, "--store");
    let store = match explicit_store {
        Some("open") => Store::Open,
        Some("play") | None => Store::Play,
        Some(o) => bail!("unknown store `{o}` (use play or open)"),
    };
    let level = opt(args, "--android").or_else(|| opt(args, "--api")).map(str::to_string);
    let host = probe::probe();
    let p = plan::plan(&host, store);
    if p.hypervisor_feature_missing {
        print!(
            "Droidport needs the Windows feature \"Windows Hypervisor Platform\" to run Android.\n\
             Enable it now? Windows asks for administrator approval, then you restart the PC. [Y/n] "
        );
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim().is_empty() || line.trim().eq_ignore_ascii_case("y") {
            return enable_hypervisor();
        }
        bail!("setup cannot continue without Windows Hypervisor Platform");
    }
    if !p.ready() {
        doctor(false)?;
        bail!("setup cannot continue on this PC; see the BLOCKER notes above");
    }
    if ipc::broker_running().await {
        println!("Stopping the running broker…");
        let _ = ipc::call(&Request::Quit, |_| {}).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let accept_licenses = flag(args, "--accept-licenses");
    let runtime = crate::setup::prepare(
        &p,
        store,
        level.as_deref(),
        explicit_store.is_some(),
        |cat| accept_on_console(cat, accept_licenses),
        console_steps(),
    )
    .await?;
    println!("Android: {} ({})", runtime.describe(), runtime.sdk_root.display());
    let st = State::load();

    // First boot creates the quickboot snapshot, so every later start is a hot boot.
    if emu::discover(paths::AVD_NAME).is_none() {
        println!("First boot of Android (one-time, ~1–2 min)…");
        let spec = crate::host::vm::launch_spec(&st)?;
        let tb = Instant::now();
        let disc = tokio::task::spawn_blocking(move || emu::spawn(&spec)).await??;
        let vm = emu::Vm::attach(disc).await?;
        vm.wait_booted(Duration::from_secs(900)).await?;
        println!("  booted in {:.0} s; saving snapshot…", tb.elapsed().as_secs_f64());
        let ts = vm.hibernate(Duration::from_secs(180)).await?;
        println!("  snapshot saved in {:.1} s", ts.as_secs_f64());
    }
    if !flag(args, "--no-associate") {
        if let Err(e) = crate::shell::register_file_types() {
            eprintln!("warning: file associations: {e:#}");
        }
    }
    if let Err(e) = crate::shell::ensure_phone_shortcut() {
        eprintln!("warning: Start Menu entry: {e:#}");
    }
    println!(
        "\nDroidport is ready ({:.0} s). Open \"Android Phone\" from the Start Menu: it is Android as a\n\
         phone you can turn on and off, with Google Play, Settings and your apps. Drop .apk files on\n\
         it to install them; installed apps also get Start Menu entries and their own windows.",
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

fn inspect(files: &[&String]) -> Result<()> {
    if files.is_empty() {
        bail!("usage: droidport inspect <file.apk>...");
    }
    for f in files {
        let (info, icon) = crate::apk::inspect(std::path::Path::new(f.as_str()), true)?;
        println!("{f}");
        println!("  package      {}", info.package);
        println!("  label        {}", info.label);
        println!("  version      {} ({})", info.version_name, info.version_code);
        println!("  sdk          min {} / target {}", info.min_sdk, info.target_sdk);
        println!("  launcher     {}", info.launcher.as_deref().unwrap_or("-"));
        println!("  orientation  {:?}", info.orientation);
        println!("  native ABIs  {}", if info.native_abis.is_empty() { "none (pure Java/Kotlin)".into() } else { info.native_abis.join(", ") });
        if let Some(s) = &info.split {
            println!("  split        {s}");
        }
        if let Some(img) = icon {
            let out = std::env::current_dir()?.join(format!("{}.png", info.package));
            img.save(&out)?;
            println!("  icon         {}", out.display());
        }
    }
    Ok(())
}
