//! Java-free SDK provisioner: resolves packages straight from Google's repository manifests,
//! downloads them with resumable multi-connection transfers, verifies SHA-1, extracts in
//! parallel, and writes a tuned AVD. Replaces sdkmanager + avdmanager (+ a JDK) entirely.

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::plan::{Store, VmProfile};
use crate::{info, paths};

const REPO_BASE: &str = "https://dl.google.com/android/repository/";

#[derive(Debug, Clone)]
pub struct Archive {
    pub url: String,
    pub size: u64,
    pub sha1: String,
}

#[derive(Debug, Clone)]
pub struct RemotePackage {
    pub path: String,
    pub display: String,
    pub version: String,
    pub archive: Archive,
    pub license_id: Option<String>,
    /// Oldest emulator (major, minor, micro) this package runs on, if it says.
    pub min_emulator: Option<(u32, u32, u32)>,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub emulator: RemotePackage,
    pub image: RemotePackage,
    /// The image's SDK level (`37.0`).
    pub level: String,
    pub licenses: Vec<(String, String)>,
}

/// "37.3.10" -> (37, 3, 10).
pub fn version_key(v: &str) -> (u32, u32, u32) {
    let mut it = v.trim().split(['.', ' ', '-']).map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("droidport/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()?)
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String> {
    let r = client.get(url).send().await?.error_for_status()?;
    Ok(r.text().await?)
}

fn child<'a>(n: roxmltree::Node<'a, 'a>, name: &str) -> Option<roxmltree::Node<'a, 'a>> {
    n.children().find(|c| c.has_tag_name(name))
}

fn text_of(n: Option<roxmltree::Node>) -> String {
    n.and_then(|n| n.text()).unwrap_or("").trim().to_string()
}

fn revision(pkg: roxmltree::Node) -> String {
    let Some(r) = child(pkg, "revision") else { return String::new() };
    ["major", "minor", "micro"]
        .iter()
        .filter_map(|p| child(r, p).and_then(|n| n.text()))
        .collect::<Vec<_>>()
        .join(".")
}

/// Selects the archive for Windows x64 (or a host-independent archive).
fn pick_archive(pkg: roxmltree::Node, base: &str) -> Option<Archive> {
    let archives = child(pkg, "archives")?;
    for a in archives.children().filter(|c| c.has_tag_name("archive")) {
        let os = text_of(child(a, "host-os"));
        let arch = text_of(child(a, "host-arch"));
        if !(os.is_empty() || os == "windows") || !(arch.is_empty() || arch == "x64") {
            continue;
        }
        let complete = child(a, "complete")?;
        let url = text_of(child(complete, "url"));
        return Some(Archive {
            url: if url.starts_with("http") { url } else { format!("{base}{url}") },
            size: text_of(child(complete, "size")).parse().ok()?,
            sha1: text_of(child(complete, "checksum")).to_lowercase(),
        });
    }
    None
}

fn stable(pkg: roxmltree::Node) -> bool {
    child(pkg, "channelRef").and_then(|c| c.attribute("ref")) == Some("channel-0")
}

fn parse_package(pkg: roxmltree::Node, base: &str) -> Option<RemotePackage> {
    let min_emulator = child(pkg, "dependencies")
        .and_then(|d| d.children().find(|c| c.has_tag_name("dependency") && c.attribute("path") == Some("emulator")))
        .and_then(|d| child(d, "min-revision"))
        .map(|r| {
            let n = |p: &str| child(r, p).and_then(|n| n.text()?.trim().parse().ok()).unwrap_or(0);
            (n("major"), n("minor"), n("micro"))
        });
    Some(RemotePackage {
        min_emulator,
        path: pkg.attribute("path")?.to_string(),
        display: text_of(child(pkg, "display-name")),
        version: revision(pkg),
        archive: pick_archive(pkg, base)?,
        license_id: child(pkg, "uses-license").and_then(|l| l.attribute("ref")).map(str::to_string),
    })
}

pub fn parse_emulator(xml: &str) -> Result<(RemotePackage, Vec<(String, String)>)> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let licenses = root
        .children()
        .filter(|c| c.has_tag_name("license"))
        .filter_map(|l| Some((l.attribute("id")?.to_string(), l.text().unwrap_or("").trim().to_string())))
        .collect();
    let emu = root
        .children()
        .filter(|c| c.has_tag_name("remotePackage") && c.attribute("path") == Some("emulator") && stable(*c))
        .find_map(|p| parse_package(p, REPO_BASE))
        .ok_or_else(|| anyhow!("no stable Windows x64 emulator in repository manifest"))?;
    Ok((emu, licenses))
}

pub fn parse_image(xml: &str, tag: &str, level: &str) -> Result<RemotePackage> {
    let doc = roxmltree::Document::parse(xml)?;
    let want = format!("system-images;android-{level};{tag};x86_64");
    let base = format!("{REPO_BASE}sys-img/{tag}/");
    doc.root_element()
        .children()
        .filter(|c| c.has_tag_name("remotePackage") && c.attribute("path") == Some(want.as_str()))
        .find_map(|p| parse_package(p, &base))
        .ok_or_else(|| anyhow!("{want} not found in repository manifest"))
}

/// The newest released (not preview, not canary) x86_64 `tag` image level in a manifest.
pub fn latest_level(xml: &str, tag: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let suffix = format!(";{tag};x86_64");
    doc.root_element()
        .children()
        .filter(|c| c.has_tag_name("remotePackage") && stable(*c))
        .filter_map(|c| c.attribute("path")?.strip_prefix("system-images;android-")?.strip_suffix(suffix.as_str()))
        .filter_map(|level| Some((crate::probe::level_key(level)?, level.to_string())))
        .max()
        .map(|(_, level)| level)
}

/// The emulator and an x86_64 image for `store`: Android `level` (`37.0`), or the newest
/// released one.
pub async fn catalog(store: Store, level: Option<&str>) -> Result<Catalog> {
    let client = http()?;
    let tag = store.tag();
    let repo_url = format!("{REPO_BASE}repository2-3.xml");
    let img_url = format!("{REPO_BASE}sys-img/{tag}/sys-img2-3.xml");
    let (repo, imgs) = tokio::try_join!(fetch_text(&client, &repo_url), fetch_text(&client, &img_url))?;
    let (emulator, licenses) = parse_emulator(&repo)?;
    let level = match level {
        Some(l) => l.to_string(),
        None => latest_level(&imgs, tag).ok_or_else(|| anyhow!("no released x86_64 {tag} image in repository manifest"))?,
    };
    let image = parse_image(&imgs, tag, &level)?;
    if let Some(need) = image.min_emulator {
        if version_key(&emulator.version) < need {
            bail!(
                "Android {level} needs emulator {}.{}.{} but the newest released one is {}",
                need.0,
                need.1,
                need.2,
                emulator.version
            );
        }
    }
    Ok(Catalog { emulator, image, level, licenses })
}

#[derive(Serialize, Deserialize)]
struct Resume {
    size: u64,
    sha1: String,
    segments: Vec<(u64, u64, u64)>, // (start, end_inclusive, done)
}

pub struct Progress {
    pub total: u64,
    pub done: Arc<AtomicU64>,
}

/// Multi-connection resumable download with SHA-1 verification.
pub async fn download(archive: &Archive, dest: &Path, done: Arc<AtomicU64>) -> Result<()> {
    if dest.exists() && std::fs::metadata(dest)?.len() == archive.size {
        // Left by an earlier run (or put there by hand): only trusted if it checks out.
        let path = dest.to_path_buf();
        if tokio::task::spawn_blocking(move || sha1_file(&path)).await?? == archive.sha1 {
            done.fetch_add(archive.size, Ordering::Relaxed);
            return Ok(());
        }
        crate::warn!("discarding {} (checksum mismatch)", dest.display());
        std::fs::remove_file(dest)?;
    }
    let client = http()?;
    let part = dest.with_extension("part");
    let state_path = dest.with_extension("part.json");
    let mut state: Resume = std::fs::read(&state_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|s: &Resume| s.size == archive.size && s.sha1 == archive.sha1 && part.exists())
        .unwrap_or_else(|| {
            let n: u64 = if archive.size > 64 << 20 { 6 } else { 1 };
            let seg = archive.size.div_ceil(n);
            Resume {
                size: archive.size,
                sha1: archive.sha1.clone(),
                segments: (0..n)
                    .map(|i| (i * seg, ((i + 1) * seg).min(archive.size) - 1, 0))
                    .filter(|(s, e, _)| s <= e)
                    .collect(),
            }
        });
    let file = Arc::new(std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&part)?);
    file.set_len(archive.size)?;
    done.fetch_add(state.segments.iter().map(|s| s.2).sum::<u64>(), Ordering::Relaxed);

    let seg_done: Vec<Arc<AtomicU64>> = state.segments.iter().map(|s| Arc::new(AtomicU64::new(s.2))).collect();
    let mut tasks = Vec::new();
    for (i, &(start, end, _)) in state.segments.iter().enumerate() {
        let (client, file, url, sd, total) =
            (client.clone(), file.clone(), archive.url.clone(), seg_done[i].clone(), done.clone());
        tasks.push(tokio::spawn(async move {
            let mut attempts = 0;
            loop {
                let off = start + sd.load(Ordering::Relaxed);
                if off > end {
                    return Ok::<(), anyhow::Error>(());
                }
                let res = async {
                    let resp = client
                        .get(&url)
                        .header(reqwest::header::RANGE, format!("bytes={off}-{end}"))
                        .send()
                        .await?
                        .error_for_status()?;
                    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT && off != 0 {
                        bail!("server ignored range request");
                    }
                    let mut stream = resp.bytes_stream();
                    let mut pos = off;
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk?;
                        let n = chunk.len().min((end + 1 - pos) as usize);
                        file.seek_write(&chunk[..n], pos)?;
                        pos += n as u64;
                        sd.fetch_add(n as u64, Ordering::Relaxed);
                        total.fetch_add(n as u64, Ordering::Relaxed);
                        if pos > end {
                            break;
                        }
                    }
                    Ok(())
                }
                .await;
                match res {
                    Ok(()) if start + sd.load(Ordering::Relaxed) > end => return Ok(()),
                    Ok(()) => {}
                    Err(e) if attempts < 8 => {
                        attempts += 1;
                        crate::warn!("segment {i} retry {attempts}: {e:#}");
                        tokio::time::sleep(Duration::from_secs(attempts * 2)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
        }));
    }
    // Persist progress periodically so an interrupted setup resumes where it stopped.
    let saver = {
        let seg_done = seg_done.clone();
        let state_path = state_path.clone();
        let mut snapshot = Resume { size: state.size, sha1: state.sha1.clone(), segments: state.segments.clone() };
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                for (i, s) in snapshot.segments.iter_mut().enumerate() {
                    s.2 = seg_done[i].load(Ordering::Relaxed);
                }
                let _ = std::fs::write(&state_path, serde_json::to_vec(&snapshot).unwrap_or_default());
            }
        })
    };
    let results = futures_util::future::join_all(tasks).await;
    saver.abort();
    for (i, s) in state.segments.iter_mut().enumerate() {
        s.2 = seg_done[i].load(Ordering::Relaxed);
    }
    std::fs::write(&state_path, serde_json::to_vec(&state)?)?;
    for r in results {
        r??;
    }
    file.sync_all()?;
    drop(file);

    let sha = sha1_file(&part)?;
    if sha != archive.sha1 {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&state_path);
        bail!("checksum mismatch for {} (expected {}, got {sha})", archive.url, archive.sha1);
    }
    std::fs::rename(&part, dest)?;
    let _ = std::fs::remove_file(&state_path);
    Ok(())
}

pub fn sha1_file(path: &Path) -> Result<String> {
    use sha1::{Digest, Sha1};
    let mut f = File::open(path)?;
    let mut h = Sha1::new();
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Extracts `zip` into `dest`, stripping `strip` leading components, using one worker per
/// CPU (each with its own archive handle) so multi-GB images unpack in seconds.
pub fn extract(zip_path: &Path, dest: &Path, strip: usize) -> Result<()> {
    let count = zip::ZipArchive::new(File::open(zip_path)?)?.len();
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
    let next = AtomicU64::new(0);
    std::thread::scope(|scope| -> Result<()> {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| -> Result<()> {
                    let mut ar = zip::ZipArchive::new(File::open(zip_path)?)?;
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                        if i >= count {
                            return Ok(());
                        }
                        let mut entry = ar.by_index(i)?;
                        let Some(rel) = entry.enclosed_name() else { continue };
                        let rel: PathBuf = rel.components().skip(strip).collect();
                        if rel.as_os_str().is_empty() {
                            continue;
                        }
                        let out = dest.join(rel);
                        if entry.is_dir() {
                            std::fs::create_dir_all(&out)?;
                            continue;
                        }
                        if let Some(p) = out.parent() {
                            std::fs::create_dir_all(p)?;
                        }
                        let mut f = std::io::BufWriter::with_capacity(1 << 20, File::create(&out)?);
                        std::io::copy(&mut entry, &mut f)?;
                        f.flush()?;
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().map_err(|_| anyhow!("extract worker panicked"))??;
        }
        Ok(())
    })
}

pub fn human(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

/// Downloads and installs the emulator engine and system image into Droidport's own SDK. The
/// emulator is updated when the image needs a newer one than the SDK has.
pub async fn install_runtime(cat: &Catalog, store: Store, mut report: impl FnMut(u64, u64, f64)) -> Result<PathBuf> {
    paths::ensure_dirs()?;
    let sdk = paths::sdk_dir();
    let cache = paths::cache_dir();
    let level = &cat.level;
    let emu_zip = cache.join(cat.emulator.archive.url.rsplit('/').next().unwrap_or("emulator.zip"));
    let img_zip = cache.join(format!("sysimg-{}-{level}-x86_64.zip", store.tag()));
    let installed_emu = sdk.join("emulator").join("emulator.exe").exists().then(|| {
        std::fs::read_to_string(sdk.join("emulator").join("source.properties"))
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Pkg.Revision=").map(version_key)))
            .unwrap_or((0, 0, 0))
    });
    let need_emu = match (installed_emu, cat.image.min_emulator) {
        (None, _) => true,
        (Some(have), Some(need)) => have < need,
        (Some(_), None) => false,
    };
    let img_dir = sdk.join("system-images").join(format!("android-{level}")).join(store.tag());
    let need_img = !img_dir.join("x86_64").join("system.img").exists();

    let total: u64 = (if need_emu { cat.emulator.archive.size } else { 0 })
        + (if need_img { cat.image.archive.size } else { 0 });
    let done = Arc::new(AtomicU64::new(0));
    let t0 = Instant::now();
    let emu_fut = {
        let (a, p, d) = (cat.emulator.archive.clone(), emu_zip.clone(), done.clone());
        async move { if need_emu { download(&a, &p, d).await } else { Ok(()) } }
    };
    let img_fut = {
        let (a, p, d) = (cat.image.archive.clone(), img_zip.clone(), done.clone());
        async move { if need_img { download(&a, &p, d).await } else { Ok(()) } }
    };
    let both = async { tokio::try_join!(emu_fut, img_fut) };
    tokio::pin!(both);
    loop {
        tokio::select! {
            r = &mut both => { r?; break; }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                let d = done.load(Ordering::Relaxed);
                report(d, total, d as f64 / t0.elapsed().as_secs_f64().max(0.001));
            }
        }
    }
    report(total, total, 0.0);

    let sdk2 = sdk.clone();
    let img_dir2 = img_dir.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if need_emu {
            info!("extracting emulator");
            // An older emulator is moved aside rather than overwritten, so no stale files remain.
            let old = sdk2.join("emulator");
            let aside = sdk2.join("emulator.old");
            if old.exists() {
                let _ = std::fs::remove_dir_all(&aside);
                std::fs::rename(&old, &aside)?;
            }
            extract(&emu_zip, &sdk2, 0)?;
            let _ = std::fs::remove_dir_all(&aside);
            let _ = std::fs::remove_file(&emu_zip);
        }
        if need_img {
            info!("extracting system image");
            std::fs::create_dir_all(&img_dir2)?;
            extract(&img_zip, &img_dir2, 0)?;
            let _ = std::fs::remove_file(&img_zip);
        }
        Ok(())
    })
    .await??;
    if !sdk.join("emulator").join("emulator.exe").exists() {
        bail!("emulator.exe missing after extraction");
    }
    // The emulator rejects an SDK root without a platform-tools folder ("Broken AVD system path").
    std::fs::create_dir_all(sdk.join("platform-tools"))?;
    Ok(sdk)
}

/// Writes (or rewrites) Droidport's private AVD for the chosen runtime and VM profile.
/// Returns the AVD directory and whether the hardware configuration changed.
pub fn write_avd(rt: &crate::plan::Runtime, profile: &VmProfile) -> Result<(PathBuf, bool)> {
    let home = paths::avd_home();
    let dir = home.join(format!("{}.avd", paths::AVD_NAME));
    std::fs::create_dir_all(&dir)?;
    let target = if rt.level.is_empty() { rt.api.to_string() } else { rt.level.clone() };
    std::fs::write(
        home.join(format!("{}.ini", paths::AVD_NAME)),
        format!(
            "avd.ini.encoding=UTF-8\npath={}\npath.rel=avd\\{}.avd\ntarget=android-{}\n",
            dir.display(),
            paths::AVD_NAME,
            target
        ),
    )?;
    let sysdir = format!("{}\\", rt.image_rel_dir.replace('/', "\\"));
    let play = rt.tag.contains("playstore");
    let cfg = format!(
        "AvdId={avd}\n\
         avd.ini.displayname=Droidport\n\
         avd.ini.encoding=UTF-8\n\
         PlayStore.enabled={play}\n\
         abi.type={abi}\n\
         hw.cpu.arch={abi}\n\
         hw.cpu.ncore={cores}\n\
         hw.ramSize={ram}\n\
         vm.heapSize=512\n\
         disk.dataPartition.size={data}G\n\
         image.sysdir.1={sysdir}\n\
         tag.id={tag}\n\
         tag.display={tag}\n\
         target=android-{api}\n\
         hw.lcd.width=1080\n\
         hw.lcd.height=1920\n\
         hw.lcd.density=320\n\
         hw.initialOrientation=portrait\n\
         hw.keyboard=yes\n\
         hw.mainKeys=no\n\
         hw.dPad=no\n\
         hw.trackBall=no\n\
         hw.gpu.enabled=yes\n\
         hw.gpu.mode={gpu}\n\
         hw.camera.back=none\n\
         hw.camera.front=none\n\
         hw.audioInput=yes\n\
         hw.audioOutput=yes\n\
         hw.gps=yes\n\
         hw.battery=yes\n\
         hw.accelerometer=yes\n\
         hw.sensors.orientation=yes\n\
         hw.sensors.proximity=no\n\
         hw.sdCard=no\n\
         showDeviceFrame=no\n\
         skin.dynamic=yes\n\
         skin.name=1080x1920\n\
         skin.path=_no_skin\n\
         fastboot.forceColdBoot=no\n\
         fastboot.forceFastBoot=yes\n\
         runtime.network.latency=none\n\
         runtime.network.speed=full\n",
        avd = paths::AVD_NAME,
        abi = rt.abi,
        cores = profile.cores,
        ram = profile.memory_mb,
        data = profile.data_gb,
        tag = rt.tag,
        api = target,
        gpu = profile.gpu,
    );
    let path = dir.join("config.ini");
    // Compare ignoring display slots the emulator persists at runtime.
    let normalize = |s: &str| -> Vec<String> {
        s.lines().map(|l| l.replace(' ', "")).filter(|l| !l.starts_with("hw.display") && !l.is_empty()).collect()
    };
    let changed = std::fs::read_to_string(&path).map(|old| normalize(&old) != normalize(&cfg)).unwrap_or(true);
    if changed {
        std::fs::write(&path, cfg)?;
        // Hardware changed: the old quickboot snapshot no longer matches.
        let _ = std::fs::remove_dir_all(dir.join("snapshots").join("default_boot"));
    }
    std::fs::write(dir.join("quickbootChoice.ini"), "saveOnExit = true\n")?;
    Ok((dir, changed))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = r#"<?xml version="1.0"?>
<sdk:sdk-repository xmlns:sdk="http://schemas.android.com/sdk/android/repo/repository2/03">
  <license id="android-sdk-license" type="text">Terms and Conditions</license>
  <remotePackage path="emulator"><revision><major>37</major><minor>4</minor><micro>3</micro></revision>
    <channelRef ref="channel-2"/><archives><archive><complete><size>1</size><checksum>aa</checksum><url>beta.zip</url></complete><host-os>windows</host-os><host-arch>x64</host-arch></archive></archives></remotePackage>
  <remotePackage path="emulator"><revision><major>37</major><minor>3</minor><micro>10</micro></revision>
    <display-name>Android Emulator</display-name><uses-license ref="android-sdk-license"/>
    <channelRef ref="channel-0"/><archives>
      <archive><complete><size>10</size><checksum type="sha1">AB12</checksum><url>emulator-linux_x64-1.zip</url></complete><host-os>linux</host-os><host-arch>x64</host-arch></archive>
      <archive><complete><size>20</size><checksum type="sha1">CD34</checksum><url>emulator-windows_x64-1.zip</url></complete><host-os>windows</host-os><host-arch>x64</host-arch></archive>
    </archives></remotePackage>
</sdk:sdk-repository>"#;

    #[test]
    fn picks_stable_windows_emulator() {
        let (emu, lic) = parse_emulator(REPO).unwrap();
        assert_eq!(emu.version, "37.3.10");
        assert_eq!(emu.archive.size, 20);
        assert_eq!(emu.archive.sha1, "cd34");
        assert_eq!(emu.archive.url, "https://dl.google.com/android/repository/emulator-windows_x64-1.zip");
        assert_eq!(lic[0].0, "android-sdk-license");
    }

    #[test]
    fn picks_image_by_path() {
        let xml = r#"<sdk:sdk-sys-img xmlns:sdk="x"><remotePackage path="system-images;android-35;google_apis;x86_64">
          <revision><major>9</major></revision><channelRef ref="channel-0"/><archives><archive><complete>
          <size>5</size><checksum type="sha1">ff</checksum><url>x86_64-35_r09.zip</url></complete></archive></archives>
          </remotePackage></sdk:sdk-sys-img>"#;
        let p = parse_image(xml, "google_apis", "35").unwrap();
        assert_eq!(p.archive.url, "https://dl.google.com/android/repository/sys-img/google_apis/x86_64-35_r09.zip");
        assert!(parse_image(xml, "google_apis", "36").is_err());
    }

    #[test]
    fn newest_released_image_and_its_emulator() {
        let pkg = |level: &str, tag: &str, abi: &str| {
            format!(
                r#"<remotePackage path="system-images;android-{level};{tag};{abi}"><revision><major>1</major></revision>
                <dependencies><dependency path="emulator"><min-revision><major>37</major><minor>2</minor><micro>0</micro></min-revision></dependency></dependencies>
                <channelRef ref="channel-0"/><archives><archive><complete><size>5</size><checksum>ff</checksum><url>{level}.zip</url></complete></archive></archives></remotePackage>"#
            )
        };
        let tag = "google_apis_playstore";
        let xml = format!(
            "<sdk:sdk-sys-img xmlns:sdk=\"x\">{}{}{}{}{}{}{}</sdk:sdk-sys-img>",
            pkg("36.1", tag, "x86_64"),
            pkg("37.0", tag, "x86_64"),
            pkg("37.2", "google_apis_playstore_ps16k", "x86_64"),
            pkg("38.0-beta1", tag, "x86_64"),
            pkg("CANARY", tag, "x86_64"),
            pkg("36-ext19", tag, "x86_64"),
            pkg("38.0", tag, "arm64-v8a"),
        );
        assert_eq!(latest_level(&xml, tag).as_deref(), Some("37.0"));
        assert_eq!(parse_image(&xml, tag, "37.0").unwrap().min_emulator, Some((37, 2, 0)));
        assert!(version_key("37.3.10") >= (37, 2, 0) && version_key("36.5.11") < (37, 2, 0));
    }
}
