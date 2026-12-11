//! Droidport is one program, `Droidport.exe`. Run from anywhere (a download), it installs itself
//! for the current user like other per-user apps (no administrator rights):
//!
//! - `%LOCALAPPDATA%\Programs\Droidport\Droidport.exe`, the windowed program that shortcuts,
//!   file associations and uninstall entries start;
//! - `bin\droidport.exe` next to it, the same program marked as a console program, so the
//!   `droidport` command works in terminals (it is on the user's PATH);
//! - "Android Phone" in the Start Menu, "Droidport" in Installed apps, "Install with
//!   Droidport" for app files.
//!
//! A newer `Droidport.exe` run later updates the installed one in place.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::ipc::{self, Request};
use crate::state::State;
use crate::{emu, paths, shell};

/// The console twin of a windowed PE image: the same program with the console subsystem, so
/// terminals wait for it and show its output. An Authenticode signature would no longer match
/// the changed header, so it is dropped (the windowed program keeps its own).
pub fn console_twin(image: &[u8]) -> Result<Vec<u8>> {
    let rd16 = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let rd32 = |b: &[u8], o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    ensure!(image.len() > 0x40 && &image[..2] == b"MZ", "not a Windows program");
    let pe = rd32(image, 0x3C) as usize;
    ensure!(image.len() > pe + 24 + 240 && &image[pe..pe + 4] == b"PE\0\0", "not a Windows program");
    let opt = pe + 24;
    let dirs = opt + if rd16(image, opt) == 0x20b { 112 } else { 96 };
    let mut out = image.to_vec();
    out[opt + 68..opt + 70].copy_from_slice(&crate::win::SUBSYSTEM_CONSOLE.to_le_bytes());
    // Data directory 4, the certificate table: a file offset, at the end of the file.
    let (cert_at, cert_len) = (rd32(&out, dirs + 32) as usize, rd32(&out, dirs + 36) as usize);
    if cert_len > 0 {
        out[dirs + 32..dirs + 40].fill(0);
        if cert_at > 0 && cert_at + cert_len >= out.len().saturating_sub(8) && cert_at <= out.len() {
            out.truncate(cert_at);
        }
    }
    let ck = opt + 64;
    if rd32(&out, ck) != 0 {
        let sum = pe_checksum(&out, ck);
        out[ck..ck + 4].copy_from_slice(&sum.to_le_bytes());
    }
    Ok(out)
}

/// The PE image checksum (as `CheckSumMappedFile` computes it), skipping the field at `ck`.
fn pe_checksum(b: &[u8], ck: usize) -> u32 {
    let mut sum: u64 = 0;
    let mut i = 0;
    while i < b.len() {
        if i == ck {
            i += 4;
            continue;
        }
        let w = if i + 1 < b.len() { u16::from_le_bytes([b[i], b[i + 1]]) } else { b[i] as u16 };
        sum += w as u64;
        sum = (sum & 0xffff) + (sum >> 16);
        i += 2;
    }
    sum = (sum & 0xffff) + (sum >> 16);
    sum as u32 + b.len() as u32
}

fn same_dir(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().trim_matches('"').trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b)
}

/// `list` (a PATH value) with `dir` appended, or None if it is already there.
pub fn path_with(list: &str, dir: &str) -> Option<String> {
    if list.split(';').any(|p| same_dir(p, dir)) {
        return None;
    }
    let base = list.trim_end_matches(';');
    Some(if base.is_empty() { dir.to_string() } else { format!("{base};{dir}") })
}

/// `list` without `dir`, or None if it isn't there.
pub fn path_without(list: &str, dir: &str) -> Option<String> {
    let parts: Vec<&str> = list.split(';').collect();
    let kept: Vec<&str> = parts.iter().copied().filter(|p| !same_dir(p, dir)).collect();
    (kept.len() != parts.len()).then(|| kept.join(";"))
}

/// Edits the user's PATH (HKCU\Environment), keeping its value type, and tells running
/// programs (Explorer, so new terminals) about it.
fn edit_user_path(edit: impl FnOnce(&str) -> Option<String>) -> Result<bool> {
    let key = windows_registry::CURRENT_USER.create("Environment")?;
    let expand = key.get_type("Path").map(|t| t == windows_registry::Type::ExpandString).unwrap_or(true);
    let current = key.get_string("Path").unwrap_or_default();
    let Some(new) = edit(&current) else { return Ok(false) };
    if expand {
        key.set_expand_string("Path", &new)?;
    } else {
        key.set_string("Path", &new)?;
    }
    broadcast_environment();
    Ok(true)
}

fn broadcast_environment() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE};
    let name = crate::win::wide("Environment");
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(name.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            2000,
            None,
        );
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    }
}

/// This copy is the installed program.
pub fn running_installed() -> bool {
    std::env::current_exe().is_ok_and(|me| same_file(&me, &paths::installed_exe()))
}

/// Droidport is installed, and it is exactly this program.
pub fn installed_is_this() -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    let installed = paths::installed_exe();
    if same_file(&me, &installed) {
        return true;
    }
    match (std::fs::read(&me), std::fs::read(&installed)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Writes `bytes` as `target`. A running copy of `target` can't be overwritten but can be
/// renamed, so the old file is moved aside first (and removed once nothing runs it).
fn replace_file(target: &Path, bytes: &[u8]) -> Result<()> {
    let dir = target.parent().context("no folder")?;
    std::fs::create_dir_all(dir)?;
    let name = target.file_name().context("no file name")?.to_string_lossy().to_string();
    let new = dir.join(format!("{name}.new"));
    // A new file, not a copy: the downloaded file's "from the internet" mark stays behind.
    std::fs::write(&new, bytes).with_context(|| format!("writing {}", new.display()))?;
    if target.exists() {
        let old = (0..100).map(|i| dir.join(format!("{name}.old{i}"))).find(|p| !p.exists()).context("too many old copies")?;
        std::fs::rename(target, &old).with_context(|| format!("replacing {}", target.display()))?;
    }
    std::fs::rename(&new, target)?;
    remove_old_copies(dir);
    Ok(())
}

fn remove_old_copies(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.contains(".exe.old") || name.ends_with(".exe.new") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Turns the phone off (saving Android) and ends the background part of Droidport, so its
/// program can be replaced or removed.
async fn stop_broker() {
    if !ipc::broker_running().await {
        return;
    }
    let _ = ipc::call(&Request::Quit, |_| {}).await;
    for _ in 0..240 {
        if !ipc::broker_running().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Its pipe closes just before the process ends.
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Installs (or updates) this program for the current user and points everything that starts
/// Droidport at it. Returns the installed program.
pub async fn install(mut report: impl FnMut(&str)) -> Result<PathBuf> {
    let me = std::env::current_exe()?;
    let exe = paths::installed_exe();
    let image = std::fs::read(&me).with_context(|| format!("reading {}", me.display()))?;
    let replacing = !same_file(&me, &exe);
    if replacing && ipc::broker_running().await {
        report("Turning the phone off to update Droidport (your apps and data are kept)…");
        stop_broker().await;
    }
    report("Installing Droidport…");
    if replacing {
        replace_file(&exe, &image)?;
    }
    replace_file(&paths::cli_exe(), &console_twin(&image)?)?;
    let bin = paths::cli_exe().parent().map(Path::to_path_buf).unwrap_or_default();
    let bin = bin.display().to_string();
    if let Err(e) = edit_user_path(|p| path_with(p, &bin)) {
        crate::warn!("adding Droidport to PATH: {e:#}");
    }
    shell::register_self(&exe, image.len() as u64 * 2)?;
    // Everything that starts Droidport now starts the installed program.
    let st = State::load();
    for app in st.apps.values() {
        if let Err(e) = shell::integrate(app) {
            crate::warn!("shortcut for {}: {e:#}", app.package);
        }
    }
    if let Err(e) = shell::register_file_types() {
        crate::warn!("file associations: {e:#}");
    }
    shell::ensure_phone_shortcut()?;
    let moved = shell::retarget_links(&exe);
    crate::info!("installed Droidport {} at {} ({moved} older shortcut(s) updated)", env!("CARGO_PKG_VERSION"), exe.display());
    Ok(exe)
}

/// Removes Droidport from Windows: its shortcuts, Installed-apps entries, file associations,
/// PATH entry and program files. With `remove_data`, also Android itself and everything on it
/// (`%LOCALAPPDATA%\Droidport`); otherwise that stays for a later install.
pub async fn uninstall(remove_data: bool) -> Result<()> {
    stop_broker().await;
    if let Some(d) = emu::discover(paths::AVD_NAME) {
        if remove_data {
            crate::win::kill_process(d.pid);
            crate::win::wait_exit(d.pid, Duration::from_secs(20));
        } else if let Ok(vm) = emu::Vm::attach(d).await {
            let _ = vm.hibernate(Duration::from_secs(120)).await;
        }
    }
    let st = State::load();
    for app in st.apps.values() {
        shell::remove(app);
    }
    shell::unregister_file_types();
    shell::remove_tool_shortcuts();
    let _ = std::fs::remove_dir(shell::start_menu_dir());
    shell::unregister_self();
    let bin = paths::cli_exe().parent().map(|p| p.display().to_string()).unwrap_or_default();
    if let Err(e) = edit_user_path(|p| path_without(p, &bin)) {
        crate::warn!("removing Droidport from PATH: {e:#}");
    }
    if remove_data {
        let root = paths::root();
        if root.exists() {
            std::fs::remove_dir_all(&root).with_context(|| format!("deleting {}", root.display()))?;
        }
    }
    remove_program_files()
}

/// Deletes the install folder. The running program can't delete itself, but it can move
/// itself out (into the temporary folder, which Windows cleans up).
fn remove_program_files() -> Result<()> {
    let dir = paths::install_dir();
    if !dir.exists() {
        return Ok(());
    }
    let me = std::env::current_exe().ok();
    let tmp = std::env::temp_dir();
    for entry in walk(&dir) {
        if std::fs::remove_file(&entry).is_ok() {
            continue;
        }
        if me.as_deref().is_some_and(|m| same_file(m, &entry)) || entry.extension().is_some_and(|e| e == "exe") {
            let aside = tmp.join(format!("Droidport-removed-{}-{}.exe", std::process::id(), entry.file_name().unwrap_or_default().to_string_lossy()));
            if std::fs::rename(&entry, &aside).is_err() {
                bail!("{} is in use; close Droidport and try again", entry.display());
            }
        }
    }
    let _ = std::fs::remove_dir(dir.join("bin"));
    let _ = std::fs::remove_dir(&dir);
    Ok(())
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal PE32+ header: subsystem, checksum and a certificate table at the end.
    fn fake_pe(cert: bool) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[..2].copy_from_slice(b"MZ");
        b[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        let opt = 0x80 + 24;
        b[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        b[opt + 68..opt + 70].copy_from_slice(&2u16.to_le_bytes());
        b[opt + 64..opt + 68].copy_from_slice(&0x1234u32.to_le_bytes());
        if cert {
            let dirs = opt + 112;
            b[dirs + 32..dirs + 36].copy_from_slice(&0x400u32.to_le_bytes());
            b[dirs + 36..dirs + 40].copy_from_slice(&0x20u32.to_le_bytes());
            b.extend_from_slice(&[0xAB; 0x20]);
        }
        b
    }

    #[test]
    fn console_twin_changes_only_what_it_must() {
        let gui = fake_pe(true);
        let con = console_twin(&gui).unwrap();
        let opt = 0x80 + 24;
        assert_eq!(u16::from_le_bytes([con[opt + 68], con[opt + 69]]), 3, "console subsystem");
        assert_eq!(con.len(), 0x400, "signature removed");
        assert!(con[opt + 112 + 32..opt + 112 + 40].iter().all(|&x| x == 0), "certificate entry cleared");
        let ck = u32::from_le_bytes(con[opt + 64..opt + 68].try_into().unwrap());
        assert_eq!(ck, pe_checksum(&con, opt + 64), "checksum recomputed");
        // Everything else is untouched.
        let differ = gui.iter().zip(&con).enumerate().filter(|(_, (a, b))| a != b).map(|(i, _)| i).collect::<Vec<_>>();
        assert!(differ.iter().all(|&i| (opt + 64..opt + 70).contains(&i) || (opt + 144..opt + 152).contains(&i)), "{differ:?}");
        assert!(console_twin(b"not a program").is_err());
    }

    #[test]
    fn path_entries_are_added_and_removed_once() {
        let dir = r"C:\Users\u\AppData\Local\Programs\Droidport\bin";
        assert_eq!(path_with("", dir).as_deref(), Some(dir));
        assert_eq!(path_with(r"C:\a;C:\b;", dir).unwrap(), format!(r"C:\a;C:\b;{dir}"));
        assert_eq!(path_with(&format!(r"C:\a;{}\", dir.to_uppercase()), dir), None, "already there");
        assert_eq!(path_without(&format!(r"C:\a;{dir};%USERPROFILE%\x"), dir).as_deref(), Some(r"C:\a;%USERPROFILE%\x"));
        assert_eq!(path_without(r"C:\a", dir), None);
    }
}
