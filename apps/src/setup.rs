//! Getting Android ready: choosing the Android to run (or downloading the newest one with
//! Google Play) and writing the phone's configuration. Shared by the setup window and
//! `droidport setup`; neither prints nor asks anything itself.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::plan::{self, Backend, Store};
use crate::state::State;
use crate::{emu, paths, probe, sdk};

pub enum Step {
    Status(String),
    /// Downloading: bytes so far, of total, bytes per second. Unpacking follows `done == total`.
    Download { done: u64, total: u64, rate: f64 },
}

/// Android is set up: a runtime is chosen and its emulator and system image are on disk.
pub fn android_ready(st: &State) -> bool {
    st.runtime.as_ref().is_some_and(|r| {
        r.sdk_root.join(&r.image_rel_dir).join("system.img").exists() && r.sdk_root.join("emulator").join("emulator.exe").exists()
    })
}

/// Downloads the emulator and an Android image for `store` (Android `level`, or the newest
/// released one) into Droidport's own SDK, once `accept` agrees to Google's license for them.
pub async fn download_runtime(
    store: Store,
    level: Option<&str>,
    accept: impl FnOnce(&sdk::Catalog) -> Result<bool>,
    report: &mut impl FnMut(Step),
) -> Result<plan::Runtime> {
    report(Step::Status("Looking up the newest Android on dl.google.com…".into()));
    let cat = sdk::catalog(store, level).await?;
    if !accept(&cat)? {
        bail!("the Android Software Development Kit License was not accepted");
    }
    let sdk_root = sdk::install_runtime(&cat, store, |done, total, rate| report(Step::Download { done, total, rate })).await?;
    let s = probe::inspect_sdk(&sdk_root, true).context("inspecting the downloaded Android")?;
    plan::runtime_in(&s, store.tag(), &cat.level).context("the downloaded Android image is not usable")
}

/// Chooses the Android to run (the one already set up, a matching image already on this PC,
/// or the newest released one, downloaded) and writes the phone's configuration for it. It
/// doesn't start Android: the first start makes the phone.
pub async fn prepare(
    plan: &plan::Plan,
    store: Store,
    level: Option<&str>,
    explicit_store: bool,
    accept: impl FnOnce(&sdk::Catalog) -> Result<bool>,
    mut report: impl FnMut(Step),
) -> Result<plan::Runtime> {
    paths::ensure_dirs()?;
    let st = State::load();
    // An Android that is already set up stays as it is: changing it starts a fresh phone, which
    // `droidport android` does with a confirmation and a backup.
    let current = st.runtime.clone().filter(|_| android_ready(&st));
    if let Some(r) = &current {
        let other_store = explicit_store && r.tag != store.tag();
        let other_level = level.is_some_and(|l| l != "latest" && l != r.level);
        if other_store || other_level {
            bail!(
                "this phone already runs {}; to change it, run `droidport android {} --store {}`",
                r.describe(),
                level.unwrap_or("latest"),
                if store == Store::Play { "play" } else { "open" }
            );
        }
    }
    // A first setup reuses an image already on this PC only if it is the store asked for (Google
    // Play by default) and the Android asked for; otherwise it downloads the newest released one.
    let reusable = plan.runtime.clone().filter(|r| r.tag == store.tag() && level.is_none_or(|l| l == "latest" || l == r.level));
    let runtime = match current.or(reusable) {
        Some(r) => r,
        None => match download_runtime(store, level.filter(|l| *l != "latest"), accept, &mut report).await {
            Ok(r) => r,
            Err(e) if format!("{e:#}").contains("License was not accepted") => return Err(e),
            Err(e) => match plan.runtime.clone() {
                Some(r) => {
                    report(Step::Status(format!("Could not download Android ({e:#}); using {} already on this PC", r.describe())));
                    r
                }
                None => return Err(e),
            },
        },
    };
    report(Step::Status(format!("Preparing {}…", runtime.describe())));
    // Memory, processors and storage chosen earlier are kept.
    let profile = st.profile.clone().unwrap_or_else(|| plan.profile.clone());
    let running = emu::discover(paths::AVD_NAME);
    let (_, changed) = sdk::write_avd(&runtime, &profile)?;
    if let (true, Some(d)) = (changed, running) {
        report(Step::Status("Restarting Android with its new configuration…".into()));
        let vm = emu::Vm::attach(d).await?;
        let _ = vm.hibernate(Duration::from_secs(120)).await;
        // The snapshot just written describes the old hardware.
        let _ = std::fs::remove_dir_all(paths::avd_home().join(format!("{}.avd", paths::AVD_NAME)).join("snapshots").join("default_boot"));
        let _ = sdk::write_avd(&runtime, &profile)?;
    }
    let mut st = State::load();
    st.runtime = Some(runtime.clone());
    st.profile = Some(profile);
    st.store = if runtime.tag.contains("playstore") { Store::Play } else { Store::Open };
    st.backend = Some(Backend::Vm);
    st.save()?;
    Ok(runtime)
}

/// Turns on the Windows feature Android needs ("Windows Hypervisor Platform"): Windows asks for
/// administrator approval. Waits for it; true when it is on (it works after a restart).
pub fn enable_hypervisor_platform() -> Result<bool> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, w};
    let params = HSTRING::from("/online /enable-feature /featurename:HypervisorPlatform /all /norestart /quiet");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: w!("dism.exe"),
        lpParameters: windows::core::PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info).context("administrator approval was not given")?;
        if info.hProcess.is_invalid() {
            return Ok(false);
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        // 3010: done, restart required.
        Ok(code == 0 || code == 3010)
    }
}

/// Restarts Windows (after the user agreed).
pub fn restart_windows() {
    let _ = std::process::Command::new("shutdown.exe").args(["/r", "/t", "5", "/d", "p:4:2"]).spawn();
}
