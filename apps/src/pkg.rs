//! Package operations over the native ADB connection.

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::adb::{Adb, sh_quote};
use crate::apk::InstallSet;
use crate::info;

fn parse_session(out: &str) -> Option<u32> {
    let s = out.split('[').nth(1)?.split(']').next()?;
    s.trim().parse().ok()
}

/// Streams every APK of `set` into one `pm` install session (no temp copy on the device).
pub async fn install(adb: &Adb, set: &InstallSet, mut progress: impl FnMut(u64, u64)) -> Result<()> {
    let t0 = Instant::now();
    let sizes: Vec<u64> = set.apks.iter().map(|p| std::fs::metadata(p).map(|m| m.len())).collect::<Result<_, _>>()?;
    let total: u64 = sizes.iter().sum();
    let created = adb.sh(&format!("cmd package install-create -r -t -S {total}")).await?;
    let session = parse_session(&created).with_context(|| format!("unexpected install-create reply: {created}"))?;
    let mut done = 0u64;
    let res: Result<()> = async {
        for (i, (path, size)) in set.apks.iter().zip(&sizes).enumerate() {
            let name = format!("{i}_{}.apk", path.file_stem().and_then(|s| s.to_str()).unwrap_or("split").replace(' ', "_"));
            let cmd = format!("cmd package install-write -S {size} {session} {} -", sh_quote(&name));
            let base = done;
            let out = adb
                .exec_stream(&cmd, std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(path)?), |n| {
                    progress(base + n, total)
                })
                .await?;
            let out = String::from_utf8_lossy(&out);
            if !out.contains("Success") {
                bail!("install-write failed for {}: {}", path.display(), out.trim());
            }
            done += size;
        }
        let commit = adb.shell(&format!("cmd package install-commit {session}")).await?;
        let text = commit.text() + &String::from_utf8_lossy(&commit.stderr);
        if !text.contains("Success") {
            bail!("{}", text.trim());
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        let _ = adb.sh(&format!("cmd package install-abandon {session}")).await;
        return Err(e);
    }
    for (host, device) in &set.obbs {
        push_file(adb, host, device).await?;
    }
    info!("installed {} ({} files, {} MB) in {:?}", set.info.package, set.apks.len(), total >> 20, t0.elapsed());
    Ok(())
}

/// Copies a host file to the device by streaming it into `head -c` (exits after exactly
/// `size` bytes, so completion is observable without the sync protocol).
pub async fn push_file(adb: &Adb, host: &Path, device: &str) -> Result<()> {
    let size = std::fs::metadata(host)?.len();
    let dir = device.rsplit_once('/').map(|(d, _)| d).unwrap_or("/sdcard");
    let cmd = format!("sh -c {}", sh_quote(&format!("mkdir -p {} && head -c {size} > {}", sh_quote(dir), sh_quote(device))));
    adb.exec_stream(&cmd, std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(host)?), |_| {}).await?;
    let got = adb.sh(&format!("stat -c %s {}", sh_quote(device))).await?;
    if got.trim() != size.to_string() {
        bail!("pushing {} to {device}: wrote {got} of {size} bytes", host.display());
    }
    Ok(())
}

pub async fn uninstall(adb: &Adb, package: &str) -> Result<()> {
    let out = adb.shell(&format!("cmd package uninstall {}", sh_quote(package))).await?;
    let text = out.text();
    if !text.contains("Success") {
        bail!("uninstall {package}: {}{}", text.trim(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Third-party packages that have a launcher activity: (package, component).
pub async fn launchable_apps(adb: &Adb) -> Result<Vec<(String, String)>> {
    let out = adb
        .sh("cmd package query-activities --brief --user 0 -a android.intent.action.MAIN -c android.intent.category.LAUNCHER")
        .await?;
    let mut v: Vec<(String, String)> = out
        .lines()
        .map(str::trim)
        .filter(|l| l.contains('/') && !l.contains(' '))
        .filter_map(|l| Some((l.split('/').next()?.to_string(), l.to_string())))
        .collect();
    v.sort();
    v.dedup_by(|a, b| a.0 == b.0);
    Ok(v)
}

pub async fn is_installed(adb: &Adb, package: &str) -> Result<bool> {
    let o = adb.shell(&format!("pm path {}", sh_quote(package))).await?;
    Ok(o.text().contains("package:"))
}

pub async fn resolve_launcher(adb: &Adb, package: &str) -> Result<Option<String>> {
    let out = adb
        .sh(&format!(
            "cmd package resolve-activity --brief --user 0 -a android.intent.action.MAIN -c android.intent.category.LAUNCHER {}",
            sh_quote(package)
        ))
        .await?;
    Ok(out.lines().last().map(str::trim).filter(|l| l.contains('/')).map(str::to_string))
}

/// Launches (or brings to front) `component` on Android display `display_id`, the same way a
/// launcher icon tap does (NEW_TASK | RESET_TASK_IF_NEEDED), fullscreen on that display.
pub async fn start_on_display(adb: &Adb, component: &str, display_id: i32) -> Result<()> {
    let out = adb
        .shell(&format!(
            "cmd activity start-activity --user 0 --display {display_id} --windowingMode 1 \
             -a android.intent.action.MAIN -c android.intent.category.LAUNCHER -f 0x10200000 -n {}",
            sh_quote(component)
        ))
        .await?;
    let text = out.text() + &String::from_utf8_lossy(&out.stderr);
    if text.contains("Error") || text.contains("Exception") {
        bail!("starting {component}: {}", text.trim());
    }
    Ok(())
}

pub async fn force_stop(adb: &Adb, package: &str) -> Result<()> {
    adb.sh(&format!("am force-stop {}", sh_quote(package))).await.map(|_| ())
}

/// Copies an installed package's base APK to `dest` (used to build Start Menu entries for apps
/// installed inside Android, e.g. from Google Play).
pub async fn pull_base_apk(adb: &Adb, package: &str, dest: &Path) -> Result<()> {
    let paths = adb.sh(&format!("pm path {}", sh_quote(package))).await?;
    let base = paths
        .lines()
        .filter_map(|l| l.strip_prefix("package:"))
        .find(|p| p.ends_with("base.apk"))
        .or_else(|| paths.lines().filter_map(|l| l.strip_prefix("package:")).next())
        .context("package not found")?
        .trim()
        .to_string();
    let bytes = adb.exec_with_input(&format!("cat {}", sh_quote(&base)), &[]).await?;
    if bytes.len() < 4 || &bytes[..2] != b"PK" {
        bail!("could not read {base}");
    }
    std::fs::write(dest, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_id() {
        assert_eq!(super::parse_session("Success: created install session [1234567]"), Some(1_234_567));
        assert_eq!(super::parse_session("Failure"), None);
    }
}
