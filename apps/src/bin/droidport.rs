#![windows_subsystem = "windows"]
//! Droidport: one program. Run with no arguments (a double-click on the download, or "Android
//! Phone" in the Start Menu) it installs or updates itself, sets up Android when needed, and
//! opens the phone. Shortcuts, file associations and Installed apps run it with a verb. Its
//! console twin (`droidport` in terminals, made at install time) is the command line.

use droidport::install;
use droidport::ipc::{self, Request};
use droidport::state::State;
use droidport::win::{confirm, message};
use droidport::{paths, setup};

fn main() {
    unsafe {
        use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if droidport::win::console_subsystem() {
        std::process::exit(cli(args));
    }
    match args.first().map(String::as_str) {
        None => open(),
        Some("broker" | "phone" | "manage" | "launch" | "install" | "uninstall") => verb(&args),
        Some("--install") => {
            let quiet = args.iter().any(|a| a == "--quiet");
            droidport::logx::init("host", false);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            if let Err(e) = rt.block_on(install::install(|_| {})) {
                if !quiet {
                    message("Droidport", &format!("Droidport could not be installed: {e:#}"), true);
                }
                std::process::exit(1);
            }
        }
        Some("--uninstall") => uninstall(args.iter().any(|a| a == "--quiet")),
        Some(_) => {
            // A command typed against the windowed program in a terminal: answer in that terminal.
            // (The `droidport` command, the console twin, is the better way: the terminal waits.)
            droidport::win::attach_parent_console();
            std::process::exit(cli(args));
        }
    }
}

fn cli(args: Vec<String>) -> i32 {
    droidport::logx::init("cli", false);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime");
    match rt.block_on(droidport::cli::main(args)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

/// No arguments: install or update Droidport if this isn't the installed copy, set up Android
/// if it isn't yet, then open the phone.
fn open() {
    droidport::logx::init("host", false);
    if !paths::installed_exe().exists() {
        return setup_window(true, None);
    }
    if !install::running_installed() {
        if install::installed_is_this() {
            // The same Droidport again (say, the download opened twice): open the installed one.
            let _ = std::process::Command::new(paths::installed_exe()).spawn();
            return;
        }
        let from = droidport::shell::installed_version().unwrap_or_else(|| "(unknown version)".into());
        return setup_window(true, Some(from));
    }
    if !setup::android_ready(&State::load()) {
        return setup_window(false, None);
    }
    verb(&["phone".to_string()]);
}

fn setup_window(install: bool, update_from: Option<String>) {
    let android = !setup::android_ready(&State::load());
    droidport::host::setup_ui::run(droidport::host::setup_ui::Job { install, update_from, android });
}

/// What shortcuts, file associations and Installed apps start: hand the request to the running
/// broker, or become the broker.
fn verb(args: &[String]) {
    droidport::logx::init("host", false);
    let cmd = args.first().map(String::as_str).unwrap_or("phone");
    let arg = args.get(1).cloned().unwrap_or_default();
    let quiet = args.iter().any(|a| a == "--quiet");
    if cmd == "phone" && !setup::android_ready(&State::load()) {
        return setup_window(!paths::installed_exe().exists(), None);
    }
    let req = match cmd {
        "broker" => None,
        "phone" => Some(Request::Phone {
            action: if args.iter().any(|a| a == "--restore") { "restore".into() } else { arg.clone() },
        }),
        "manage" => Some(Request::Manage),
        "launch" => Some(Request::Launch { package: arg.clone() }),
        "install" => Some(Request::Install { path: arg.clone(), launch: true }),
        "uninstall" => {
            let label = State::load().apps.get(&arg).map(|a| a.label.clone()).unwrap_or(arg.clone());
            if !quiet && !confirm("Uninstall Android app", &format!("Uninstall {label} from Android?")) {
                return;
            }
            Some(Request::Uninstall { package: arg.clone() })
        }
        _ => unreachable!(),
    };

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    if let Some(r) = &req {
        // Fast path: a broker is already running; hand over and exit.
        if rt.block_on(ipc::broker_running()) {
            let res = rt.block_on(ipc::call(r, |_| {}));
            match (res, r) {
                (Err(e), _) => message("Droidport", &format!("{e:#}"), true),
                (Ok(v), Request::Uninstall { .. }) if !quiet => {
                    message("Droidport", &format!("{} was uninstalled.", v["package"].as_str().unwrap_or("The app")), false)
                }
                _ => {}
            }
            return;
        }
    }
    drop(rt);
    // No broker yet: become it, and run the request inside it.
    if let Err(e) = droidport::host::run(req) {
        message("Droidport", &format!("{e:#}"), true);
    }
}

/// Settings > Apps > Installed apps > Droidport > Uninstall.
fn uninstall(quiet: bool) {
    droidport::logx::init("host", false);
    if !quiet && !confirm("Uninstall Droidport", "Remove Droidport from this PC?") {
        return;
    }
    let remove_data = !quiet && {
        let size = dir_size(&paths::root());
        let text = format!(
            "Also delete Android and everything on it ({:.1} GB): apps, accounts, photos and files?\n\n\
             Choose No to keep it, so a later install of Droidport finds the phone as it was.",
            size as f64 / (1u64 << 30) as f64
        );
        use windows::Win32::UI::WindowsAndMessaging::{IDCANCEL, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNOCANCEL, MessageBoxW};
        use windows::core::HSTRING;
        match unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("Uninstall Droidport"), MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) } {
            IDCANCEL => return,
            r => r == IDYES,
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    match rt.block_on(install::uninstall(remove_data)) {
        Ok(()) if !quiet => message(
            "Droidport",
            if remove_data {
                "Droidport and its Android phone were removed."
            } else {
                "Droidport was removed. The Android phone is kept in %LOCALAPPDATA%\\Droidport; delete that folder to remove it too."
            },
            false,
        ),
        Ok(()) => {}
        Err(e) => {
            if !quiet {
                message("Droidport", &format!("Droidport could not be removed completely: {e:#}"), true);
            }
            std::process::exit(1);
        }
    }
}

fn dir_size(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}
