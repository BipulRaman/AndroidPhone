//! Developer diagnostics used to validate the display/frame/input pipeline against a live VM.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;

use crate::adb::Adb;
use crate::emu::{self, Vm};
use crate::pb::ctl::{
    DisplayConfiguration, DisplayConfigurations, ImageFormat, ImageTransport, Touch, TouchEvent,
    image_format::ImgFormat, image_transport::TransportChannel,
};
use crate::{paths, win};

pub async fn run(args: &[String]) -> Result<()> {
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    println!("discovered: pid={} grpc={} adb={}", disc.pid, disc.grpc_port, disc.adb_port);
    let vm = Vm::attach(disc.clone()).await?;
    let t = Instant::now();
    let adb = Adb::connect(disc.adb_port).await?;
    println!("native adb connected in {:?}: {}", t.elapsed(), adb.banner());
    let t = Instant::now();
    let abis = adb.sh("getprop ro.product.cpu.abilist").await?;
    println!("abilist={abis} ({:?})", t.elapsed());

    let mut ctl = vm.grpc.ctl.clone();
    let cfg = ctl.get_display_configurations(()).await?.into_inner();
    println!(
        "displays: userConfigurable={} max={} {:?}",
        cfg.user_configurable,
        cfg.max_displays,
        cfg.displays.iter().map(|d| (d.display, d.width, d.height, d.dpi, d.flags)).collect::<Vec<_>>()
    );
    if args.first().map(String::as_str) == Some("list") {
        return Ok(());
    }
    // The emulator normally asks a host adb server to start the guest-side multi-display
    // service. We are adb-server-free, so we start it ourselves over the native connection.
    let t = Instant::now();
    let r = adb
        .sh("am broadcast -a com.android.emulator.multidisplay.START -n com.android.emulator.multidisplay/.MultiDisplayServiceReceiver --user 0")
        .await?;
    println!("multidisplay service start ({:?}): {r}", t.elapsed());
    tokio::time::sleep(Duration::from_millis(500)).await;

    let flags: u32 = std::env::var("DP_FLAGS").ok().and_then(|v| v.parse().ok()).unwrap_or(9);
    let want = DisplayConfigurations {
        displays: vec![DisplayConfiguration { width: 1280, height: 800, dpi: 240, flags, display: 1 }],
        ..Default::default()
    };
    let t = Instant::now();
    let applied = ctl.set_display_configurations(want).await?.into_inner();
    println!("setDisplayConfigurations in {:?} -> {:?}", t.elapsed(),
        applied.displays.iter().map(|d| (d.display, d.width, d.height)).collect::<Vec<_>>());
    tokio::time::sleep(Duration::from_millis(800)).await;

    let dump = adb.sh("dumpsys display | grep -E 'Emulator 2D Display\": uniqueId' | grep -oE 'uniqueId=[^,]*|touch [A-Z]*|FLAG_[A-Z_]*' | tr '\\n' ' '").await?;
    println!("--- secondary display device: {dump}");
    Ok(())
}

pub async fn shot(args: &[String]) -> Result<()> {
    let display: u32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1);
    let w: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let h: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let fmt = if args.get(3).map(String::as_str) == Some("png") { ImgFormat::Png } else { ImgFormat::Rgba8888 };
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let vm = Vm::attach(disc).await?;
    let mut ctl = vm.grpc.ctl.clone();
    let shot = ctl
        .get_screenshot(ImageFormat { format: fmt as i32, display, width: w, height: h, ..Default::default() })
        .await?
        .into_inner();
    let f = shot.format.clone().unwrap_or_default();
    println!("req {w}x{h} {fmt:?} -> {}x{} bytes={} displayMode={:?}", f.width, f.height, shot.image.len(), f.display_mode);
    if fmt == ImgFormat::Rgba8888 && !shot.image.is_empty() {
        let out = paths::cache_dir().join(format!("diag_shot{display}.png"));
        image::save_buffer(&out, &shot.image, f.width, f.height, image::ExtendedColorType::Rgba8)?;
        println!("saved {}", out.display());
    }
    Ok(())
}

pub fn apk(args: &[String]) -> Result<()> {
    for p in args {
        let t = Instant::now();
        let (info, icon) = crate::apk::inspect(std::path::Path::new(p), true)?;
        println!("{p}\n  {info:?}\n  parsed+icon in {:?}", t.elapsed());
        if let Some(img) = icon {
            let out = paths::cache_dir().join(format!("icon_{}.png", info.package));
            img.save(&out)?;
            std::fs::write(out.with_extension("ico"), crate::apk::icon::to_ico(&img))?;
            println!("  icon -> {}", out.display());
        } else {
            println!("  (no icon rendered)");
        }
    }
    Ok(())
}

pub fn apk_icon_trace(path: &str) -> Result<()> {
    use crate::apk::{arsc::{Entry, ResTable}, axml, icon::Files};
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(path)?))?;
    let m = axml::parse(&zip.read("AndroidManifest.xml").context("manifest")?)?;
    let res = ResTable::parse(zip.read("resources.arsc").context("arsc")?).context("arsc parse")?;
    let app = m.first("application").context("app")?;
    let icon = app.attr("icon").cloned();
    println!("application icon attr: {icon:?}");
    let mut queue: Vec<u32> = match icon {
        Some(axml::Value::Ref(id)) => vec![id],
        _ => vec![],
    };
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = queue.pop() {
        if !seen.insert(id) || seen.len() > 20 {
            continue;
        }
        println!("res 0x{id:08x} type={:?} name={:?}", res.type_name(id), res.entry_name(id));
        for (cfg, e) in res.resolve(id) {
            println!("   cfg density={} sdk={} night={} lang={:?} -> {:?}", cfg.density, cfg.sdk, cfg.is_night(), cfg.lang(), e);
            if let Entry::Value(axml::Value::Str(p)) = &e {
                if p.ends_with(".xml") {
                    if let Some(bytes) = zip.read(p) {
                        if let Ok(el) = axml::parse(&bytes) {
                            println!("      xml root <{}> attrs={:?}", el.name, el.attrs.iter().map(|a| (&a.name, &a.value)).collect::<Vec<_>>());
                            for c in &el.children {
                                println!("        <{}> {:?} children={}", c.name, c.attrs.iter().map(|a| (&a.name, &a.value)).collect::<Vec<_>>(), c.children.len());
                                for a in &c.attrs {
                                    if let axml::Value::Ref(r) = a.value {
                                        queue.push(r);
                                    }
                                }
                                for cc in &c.children {
                                    println!("          <{}> {:?}", cc.name, cc.attrs.iter().map(|a| (&a.name, &a.value)).collect::<Vec<_>>());
                                    for a in &cc.attrs {
                                        if let axml::Value::Ref(r) = a.value {
                                            queue.push(r);
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        println!("      (file missing in zip)");
                    }
                }
            }
            if let Entry::Value(axml::Value::Ref(r)) = e {
                queue.push(r);
            }
        }
    }
    Ok(())
}

/// Checks Droidport's adb public-key encoding against a key pair produced by Android's own
/// tooling (e.g. `%USERPROFILE%\.android`). Prints only match/mismatch, never key material.
pub fn adbkey_check(args: &[String]) -> Result<()> {
    use rsa::pkcs8::DecodePrivateKey;
    let dir = std::path::PathBuf::from(args.first().context("usage: diag-adbkey <dir with adbkey + adbkey.pub>")?);
    let key = rsa::PrivateKey::from_pkcs8_pem(&std::fs::read_to_string(dir.join("adbkey"))?)?;
    let ours = crate::adb::auth::pubkey_line(&key)?;
    let theirs = std::fs::read_to_string(dir.join("adbkey.pub"))?;
    let b64 = |s: &str| s.split_whitespace().next().unwrap_or("").to_string();
    println!("public key encoding {}", if b64(&ours) == b64(&theirs) { "MATCHES Android's adbkey.pub" } else { "DOES NOT MATCH" });
    Ok(())
}

/// Connects with the native ADB client (including RSA auth) to `127.0.0.1:<port>`.
pub async fn adb_probe(args: &[String]) -> Result<()> {
    let port: u16 = args.first().context("usage: diag-adb <adb port>")?.parse()?;
    let t = Instant::now();
    let adb = Adb::connect(port).await?;
    println!("connected in {:?}: {}", t.elapsed(), &adb.banner()[..adb.banner().len().min(90)]);
    let props = adb.sh("echo type=$(getprop ro.build.type) secure=$(getprop ro.adb.secure) booted=$(getprop sys.boot_completed)").await?;
    println!("{props}");
    Ok(())
}

/// Saves a PNG of one window's own content (PrintWindow; never captures other apps).
pub fn capture(args: &[String]) -> Result<()> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect, PW_RENDERFULLCONTENT};
    use windows::core::HSTRING;
    let class = args.first().context("usage: diag-capture <window class> <title> <out.png>")?;
    let title = args.get(1).context("title")?;
    let out = std::path::PathBuf::from(args.get(2).context("out.png")?);
    unsafe {
        let hwnd = FindWindowW(&HSTRING::from(class.as_str()), &HSTRING::from(title.as_str()))?;
        let mut rc = RECT::default();
        GetWindowRect(hwnd, &mut rc)?;
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let _ = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT));
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        let rgba: Vec<u8> = buf.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], 255]).collect();
        image::save_buffer(&out, &rgba, w as u32, h as u32, image::ExtendedColorType::Rgba8)?;
        println!("{}x{} -> {}", w, h, out.display());
    }
    Ok(())
}

/// Samples a Droidport window's own composed content via `PrintWindow(PW_RENDERFULLCONTENT)`
/// (works while the window is covered and never captures other apps) to detect flicker,
/// tearing and blank frames: prints mean luminance per sample and saves the extremes.
pub fn flicker(args: &[String]) -> Result<()> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetClientRect, PW_RENDERFULLCONTENT};
    use windows::core::{HSTRING, w};
    let title = args.first().context("usage: diag-flicker <window title> [samples] [interval_ms]")?;
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let every: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(16);
    unsafe {
        let hwnd = FindWindowW(w!("DroidportApp"), &HSTRING::from(title.as_str()))?;
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc)?;
        let (cw, ch) = (rc.right - rc.left, rc.bottom - rc.top);
        anyhow::ensure!(cw > 0 && ch > 0, "window is minimized");
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, cw, ch);
        let old = SelectObject(mem, bmp.into());
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = cw;
        bi.bmiHeader.biHeight = -ch;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let flags = PRINT_WINDOW_FLAGS(PW_CLIENTONLY.0 | PW_RENDERFULLCONTENT);
        let mut buf = vec![0u8; (cw * ch * 4) as usize];
        let mut means = Vec::new();
        let mut hashes = std::collections::HashMap::new();
        let (mut darkest, mut brightest) = ((f64::MAX, Vec::new()), (f64::MIN, Vec::new()));
        for _ in 0..n {
            let _ = PrintWindow(hwnd, mem, flags);
            GetDIBits(mem, bmp, 0, ch as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
            let mut sum = 0u64;
            let mut cnt = 0u64;
            let mut h: u64 = 1469598103934665603;
            for px in buf.chunks_exact(4).step_by(37) {
                sum += (px[0] as u64 + px[1] as u64 + px[2] as u64) / 3;
                cnt += 1;
                h = (h ^ (px[0] as u64 | (px[1] as u64) << 8 | (px[2] as u64) << 16)).wrapping_mul(1099511628211);
            }
            let m = sum as f64 / cnt.max(1) as f64;
            means.push(m);
            *hashes.entry(h).or_insert(0) += 1;
            if m < darkest.0 {
                darkest = (m, buf.clone());
            }
            if m > brightest.0 {
                brightest = (m, buf.clone());
            }
            std::thread::sleep(Duration::from_millis(every));
        }
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        println!("client {cw}x{ch}; {} samples, {} distinct images", n, hashes.len());
        println!("{}", means.iter().map(|m| format!("{m:.0}")).collect::<Vec<_>>().join(" "));
        for (name, (_, data)) in [("darkest", darkest), ("brightest", brightest)] {
            let rgba: Vec<u8> = data.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], 255]).collect();
            let out = paths::cache_dir().join(format!("flicker_{name}.png"));
            image::save_buffer(&out, &rgba, cw as u32, ch as u32, image::ExtendedColorType::Rgba8)?;
            println!("{name}: {}", out.display());
        }
    }
    Ok(())
}

/// Verifies that FLAG_TRUSTED keeps system dialogs (runtime-permission prompts) on an app's
/// display instead of Android bouncing the whole task to the default display.
pub async fn trusted(args: &[String]) -> Result<()> {
    let flags: u32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(73 | 1024);
    let pkg = args.get(1).cloned().unwrap_or_else(|| "com.android.camera2".into());
    let perm = args.get(2).cloned().unwrap_or_else(|| "android.permission.CAMERA".into());
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let adb = Adb::connect(disc.adb_port).await?;
    let vm = Vm::attach(disc).await?;
    let mut ctl = vm.grpc.ctl.clone();
    let before = ctl.get_display_configurations(()).await?.into_inner();
    let mut want: Vec<DisplayConfiguration> = before.displays.iter().filter(|d| d.display != 0 && d.display != 3).cloned().collect();
    want.push(DisplayConfiguration { width: 720, height: 1280, dpi: 240, flags, display: 3 });
    ctl.set_display_configurations(DisplayConfigurations { displays: want.clone(), ..Default::default() }).await?;
    let id = crate::host::slots::android_display_id(&adb, 3).await?;
    let f = adb
        .sh(&format!("dumpsys display | grep -A1 'mDisplayId={id}$' | head -1; cmd display get-displays | grep 'Display id {id}:' | grep -oE 'FLAG_[A-Z_]+' | sort -u | tr '\\n' ' '"))
        .await?;
    println!("slot 3 -> android display {id}; flags requested {flags}; android reports: {f}");
    let _ = adb.sh("logcat -b events -c").await;
    let _ = adb.sh(&format!("am force-stop {pkg}; pm revoke {pkg} {perm}; pm clear-permission-flags {pkg} {perm} user-set user-fixed")).await;
    let comp = crate::pkg::resolve_launcher(&adb, &pkg).await?.context("no launcher")?;
    crate::pkg::start_on_display(&adb, &comp, id).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let ev = adb
        .sh("logcat -b events -d | grep -E 'wm_task_moved|wm_task_to_front|wm_create_activity' | sed -E 's/^.*I wm_/wm_/' | tail -12")
        .await?;
    println!("--- events\n{ev}");
    let stacks = adb.sh("am stack list | grep -E 'RootTask|taskId=' | grep -vE 'launcher|unknown'").await?;
    println!("--- stacks\n{stacks}");
    let _ = adb.sh(&format!("am force-stop {pkg}")).await;
    let restore: Vec<DisplayConfiguration> = before.displays.into_iter().filter(|d| d.display != 0).collect();
    ctl.set_display_configurations(DisplayConfigurations { displays: restore, ..Default::default() }).await?;
    Ok(())
}

/// `diag-clip [set <text>]`: Android's clipboard as the emulator sees it, or sets it.
pub async fn clip(args: &[String]) -> Result<()> {
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let vm = Vm::attach(disc).await?;
    let mut ctl = vm.grpc.ctl.clone();
    if args.first().map(String::as_str) == Some("set") {
        let text = args[1..].join(" ");
        ctl.set_clipboard(crate::pb::ctl::ClipData { text: text.clone() }).await?;
        println!("set Android's clipboard to {text:?}");
    } else {
        println!("Android's clipboard: {:?}", ctl.get_clipboard(()).await?.into_inner().text);
    }
    Ok(())
}

pub async fn vm_status() -> Result<()> {
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let vm = Vm::attach(disc.clone()).await?;
    let mut ctl = vm.grpc.ctl.clone();
    let st = ctl.get_status(()).await?.into_inner();
    let run = vm.run_state().await?;
    println!("pid {} booted={} uptime={}s run_state={:?}", disc.pid, st.booted, st.uptime / 1000, run);
    let shot = ctl
        .get_screenshot(ImageFormat { format: ImgFormat::Rgba8888 as i32, display: 0, width: 360, height: 640, ..Default::default() })
        .await?
        .into_inner();
    let f = shot.format.clone().unwrap_or_default();
    if !shot.image.is_empty() {
        let out = paths::cache_dir().join("diag_vm_display0.png");
        image::save_buffer(&out, &shot.image, f.width, f.height, image::ExtendedColorType::Rgba8)?;
        println!("display 0: {}", out.display());
    }
    Ok(())
}

pub async fn hibernate() -> Result<()> {
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let vm = Vm::attach(disc).await?;
    let avd_dir = paths::avd_home().join(format!("{}.avd", paths::AVD_NAME));
    emu::enable_save_on_exit(&avd_dir)?;
    let took = vm.hibernate(Duration::from_secs(120)).await?;
    println!("hibernated in {took:?}");
    Ok(())
}

pub async fn boot(args: &[String]) -> Result<()> {
    let qt = args.iter().any(|a| a == "--qt");
    let cold = args.iter().any(|a| a == "--cold");
    let sdk = std::path::PathBuf::from(std::env::var("LOCALAPPDATA")?).join("Android").join("Sdk");
    let spec = emu::LaunchSpec {
        sdk_root: sdk,
        avd: paths::AVD_NAME.into(),
        gpu: "host".into(),
        memory_mb: 4096,
        cores: 4,
        cold_boot: cold,
        audio: true,
        webcam: None,
        host_mic: false,
        qt_hidden: qt,
        extra: vec![],
    };
    let t0 = Instant::now();
    let disc = emu::spawn(&spec)?;
    println!("advertised after {:?} (pid {}, grpc {})", t0.elapsed(), disc.pid, disc.grpc_port);
    let vm = Vm::attach(disc).await?;
    vm.wait_booted(Duration::from_secs(300)).await?;
    println!("booted after {:?}", t0.elapsed());
    Ok(())
}

pub async fn resize(args: &[String]) -> Result<()> {
    let slot: u32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1);
    let w: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1024);
    let h: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(700);
    let dpi: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(240);
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let adb = Adb::connect(disc.adb_port).await?;
    let vm = Vm::attach(disc).await?;
    let mut ctl = vm.grpc.ctl.clone();
    let before = adb.sh("cmd display get-displays | grep -oE 'Display id [0-9]+|real [0-9]+ x [0-9]+' | tr '\\n' ' '").await?;
    let t = Instant::now();
    let applied = ctl
        .set_display_configurations(DisplayConfigurations {
            displays: vec![DisplayConfiguration { width: w, height: h, dpi, flags: 73, display: slot }],
            ..Default::default()
        })
        .await?
        .into_inner();
    println!("resize rpc {:?} -> {:?}", t.elapsed(), applied.displays.iter().map(|d| (d.display, d.width, d.height)).collect::<Vec<_>>());
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after = adb.sh("cmd display get-displays | grep -oE 'Display id [0-9]+|real [0-9]+ x [0-9]+' | tr '\\n' ' '").await?;
    let tasks = adb.sh("dumpsys activity activities | grep -E 'Display #|topResumedActivity' | head -8").await?;
    println!("before: {before}\nafter:  {after}\n{tasks}");
    Ok(())
}

pub async fn tap(args: &[String]) -> Result<()> {
    let display: i32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1);
    let x: i32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(230);
    let y: i32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(430);
    let mode = args.get(3).cloned().unwrap_or_else(|| "touch".into());
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let vm = Vm::attach(disc).await?;
    let mut ctl = vm.grpc.ctl.clone();
    let t = Instant::now();
    match mode.as_str() {
        "mouse" => {
            use crate::pb::ctl::MouseEvent;
            ctl.send_mouse(MouseEvent { x, y, buttons: 1, display }).await?;
            tokio::time::sleep(Duration::from_millis(40)).await;
            ctl.send_mouse(MouseEvent { x, y, buttons: 0, display }).await?;
        }
        _ => {
            for p in [1, 0] {
                ctl.send_touch(TouchEvent {
                    touches: vec![Touch { x, y, identifier: 7, pressure: p, ..Default::default() }],
                    display,
                })
                .await?;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }
    }
    println!("{mode} tap at ({x},{y}) on display {display} sent in {:?}", t.elapsed());
    Ok(())
}

pub async fn frames(args: &[String]) -> Result<()> {
    let display: u32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(1);
    let transport = args.get(1).cloned().unwrap_or_else(|| "shm".into());
    let disc = emu::discover(paths::AVD_NAME).context("VM is not running")?;
    let vm = Vm::attach(disc).await?;
    let mut ctl = vm.grpc.ctl.clone();
    let cfgs = ctl.get_display_configurations(()).await?.into_inner();
    let dc = cfgs.displays.iter().find(|d| d.display == display).cloned().context("no such display")?;
    println!("display {display} configured {}x{}@{}", dc.width, dc.height, dc.dpi);

    // One-shot readback for orientation/content check. Width/height must be explicit: when 0
    // the emulator scales secondary displays to the *primary* display's size.
    let shot = ctl
        .get_screenshot(ImageFormat {
            format: ImgFormat::Rgba8888 as i32,
            display,
            width: dc.width,
            height: dc.height,
            ..Default::default()
        })
        .await?
        .into_inner();
    let f = shot.format.clone().unwrap_or_default();
    println!("getScreenshot: {}x{} bytes={} rotation={:?}", f.width, f.height, shot.image.len(), f.rotation);
    if !shot.image.is_empty() {
        let out = paths::cache_dir().join(format!("diag_display{display}.png"));
        image::save_buffer(&out, &shot.image, f.width, f.height, image::ExtendedColorType::Rgba8)?;
        println!("saved {}", out.display());
    }

    let len = 3840 * 2160 * 4;
    let (handle, shm, filemem);
    match transport.as_str() {
        "file" => {
            filemem = Some(win::FileMem::create(&paths::cache_dir().join(format!("frames{display}.bin")), len)?);
            shm = None;
            handle = filemem.as_ref().unwrap().uri();
        }
        "shmpfx" => {
            let name = format!("dpframes_{}_{display}", std::process::id());
            shm = Some(win::SharedMem::create(&format!("SHM_{name}"), len)?);
            filemem = None;
            handle = name;
        }
        _ => {
            let name = format!("droidport_frames_{}_{display}", std::process::id());
            shm = Some(win::SharedMem::create(&name, len)?);
            filemem = None;
            handle = name;
        }
    }
    println!("streaming display {display} via {transport} handle={handle}");
    let req = ImageFormat {
        format: ImgFormat::Rgba8888 as i32,
        display,
        width: dc.width,
        height: dc.height,
        transport: Some(ImageTransport { channel: TransportChannel::Mmap as i32, handle }),
        ..Default::default()
    };
    let mut stream = ctl.stream_screenshot(req).await?.into_inner();
    let t0 = Instant::now();
    let mut n = 0u32;
    let mut last = None;
    // Generate damage: animate the app by swiping on the target display while we stream.
    let mut ctl2 = vm.grpc.ctl.clone();
    tokio::spawn(async move {
        for i in 0..30 {
            let y = 600 - i * 15;
            let _ = ctl2
                .send_touch(TouchEvent {
                    touches: vec![Touch { x: 640, y, identifier: 1, pressure: if i == 29 { 0 } else { 1 }, ..Default::default() }],
                    display: display as i32,
                })
                .await;
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
    });
    while let Ok(Some(img)) = tokio::time::timeout(Duration::from_secs(3), stream.next()).await {
        let img = img?;
        n += 1;
        let fm = img.format.clone().unwrap_or_default();
        if n <= 3 || n % 20 == 0 {
            println!(
                "frame seq={} {}x{} inline={} t={:?}",
                img.seq, fm.width, fm.height, img.image.len(), t0.elapsed()
            );
        }
        last = Some((fm.width, fm.height));
        if t0.elapsed() > Duration::from_secs(4) {
            break;
        }
    }
    println!("received {n} frames in {:?}", t0.elapsed());
    if let Some((w, h)) = last {
        let bytes = (w * h * 4) as usize;
        let data = if let Some(s) = &shm { s.as_slice()[..bytes].to_vec() } else { filemem.as_ref().unwrap().as_slice()[..bytes].to_vec() };
        let nonzero = data.iter().filter(|b| **b != 0).count();
        println!("shared buffer non-zero bytes: {nonzero}/{bytes}");
        let out = paths::cache_dir().join(format!("diag_mmap{display}.png"));
        image::save_buffer(&out, &data, w, h, image::ExtendedColorType::Rgba8)?;
        println!("saved {}", out.display());
    }
    Ok(())
}
