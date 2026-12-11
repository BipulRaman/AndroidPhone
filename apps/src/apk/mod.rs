//! APK inspection (manifest, label, launcher activity, orientation, ABIs, icon) and bundle
//! handling (.apks / .xapk / .apkm with split selection).

pub mod arsc;
pub mod axml;
pub mod icon;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use axml::{Element, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Orientation {
    #[default]
    Any,
    Portrait,
    Landscape,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApkInfo {
    pub package: String,
    pub version_code: i64,
    pub version_name: String,
    pub min_sdk: u32,
    pub target_sdk: u32,
    pub label: String,
    pub launcher: Option<String>,
    pub orientation: Orientation,
    pub native_abis: Vec<String>,
    pub split: Option<String>,
    pub requires_splits: bool,
}

pub fn user_language() -> String {
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buf = [0u16; 85];
    let n = unsafe { GetUserDefaultLocaleName(&mut buf) };
    if n <= 1 {
        return "en".into();
    }
    String::from_utf16_lossy(&buf[..(n - 1) as usize]).split('-').next().unwrap_or("en").to_lowercase()
}

fn orientation_of(v: Option<&Value>) -> Orientation {
    match v.and_then(Value::as_i64) {
        Some(0 | 6 | 8 | 11) => Orientation::Landscape,
        Some(1 | 7 | 9 | 12) => Orientation::Portrait,
        _ => Orientation::Any,
    }
}

fn qualify(pkg: &str, name: &str) -> String {
    if let Some(rest) = name.strip_prefix('.') {
        format!("{pkg}.{rest}")
    } else if !name.contains('.') {
        format!("{pkg}.{name}")
    } else {
        name.to_string()
    }
}

fn is_launcher(el: &Element, category: &str) -> bool {
    el.children_named("intent-filter").any(|f| {
        f.children_named("action").any(|a| a.str_attr("name") == Some("android.intent.action.MAIN"))
            && f.children_named("category").any(|c| c.str_attr("name") == Some(category))
    })
}

struct Parsed {
    info: ApkInfo,
    icon_ref: Option<u32>,
}

fn parse_manifest(m: &Element, res: Option<&arsc::ResTable>, lang: &str) -> Parsed {
    let pkg = m.str_attr("package").unwrap_or("").to_string();
    let text = |v: Option<&Value>| -> Option<String> {
        match v? {
            Value::Str(s) if !s.is_empty() => Some(s.clone()),
            Value::Ref(id) => res.and_then(|r| r.resolve_string(*id, lang)),
            _ => None,
        }
    };
    let mut info = ApkInfo {
        package: pkg.clone(),
        version_code: m.attr("versionCode").and_then(Value::as_i64).unwrap_or(0),
        version_name: text(m.attr("versionName")).unwrap_or_default(),
        split: m.str_attr("split").map(str::to_string),
        ..Default::default()
    };
    if let Some(sdk) = m.first("uses-sdk") {
        info.min_sdk = sdk.attr("minSdkVersion").and_then(Value::as_i64).unwrap_or(1) as u32;
        info.target_sdk = sdk.attr("targetSdkVersion").and_then(Value::as_i64).unwrap_or(info.min_sdk as i64) as u32;
    }
    let mut icon_ref = None;
    if let Some(app) = m.first("application") {
        info.label = text(app.attr("label")).unwrap_or_default();
        icon_ref = match app.attr("icon") {
            Some(Value::Ref(id)) => Some(*id),
            _ => None,
        };
        info.requires_splits = app.children_named("meta-data").any(|md| {
            md.str_attr("name") == Some("com.android.vending.splits.required")
                && matches!(md.attr("value"), Some(Value::Bool(true)))
        });
        let enabled = |e: &Element| !matches!(e.attr("enabled"), Some(Value::Bool(false)));
        let comps: Vec<&Element> =
            app.children.iter().filter(|c| c.name == "activity" || c.name == "activity-alias").collect();
        let launcher = comps
            .iter()
            .find(|e| enabled(e) && is_launcher(e, "android.intent.category.LAUNCHER"))
            .or_else(|| comps.iter().find(|e| enabled(e) && is_launcher(e, "android.intent.category.LEANBACK_LAUNCHER")));
        if let Some(act) = launcher {
            let name = qualify(&pkg, act.str_attr("name").unwrap_or(""));
            let target = act
                .str_attr("targetActivity")
                .map(|t| qualify(&pkg, t))
                .and_then(|t| comps.iter().find(|c| c.name == "activity" && qualify(&pkg, c.str_attr("name").unwrap_or("")) == t));
            info.orientation = orientation_of(act.attr("screenOrientation").or_else(|| target.and_then(|t| t.attr("screenOrientation"))));
            if let Some(l) = text(act.attr("label")) {
                info.label = l;
            }
            if let Some(Value::Ref(id)) = act.attr("icon") {
                icon_ref = Some(*id);
            }
            info.launcher = Some(name);
        }
    }
    if info.label.is_empty() {
        info.label = pkg.rsplit('.').next().unwrap_or(&pkg).to_string();
    }
    Parsed { info, icon_ref }
}

/// Inspects one APK. Renders the launcher icon (256 px) when `icon` is set.
pub fn inspect(path: &Path, want_icon: bool) -> Result<(ApkInfo, Option<image::RgbaImage>)> {
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(path)?))
        .with_context(|| format!("{} is not a valid APK (zip)", path.display()))?;
    let manifest = icon::Files::read(&mut zip, "AndroidManifest.xml").context("APK has no AndroidManifest.xml")?;
    let m = axml::parse(&manifest)?;
    let res = icon::Files::read(&mut zip, "resources.arsc").and_then(arsc::ResTable::parse);
    let lang = user_language();
    let Parsed { mut info, icon_ref } = parse_manifest(&m, res.as_ref(), &lang);
    let mut abis: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .filter_map(|n| {
            let rest = n.strip_prefix("lib/")?;
            let (abi, file) = rest.split_once('/')?;
            file.ends_with(".so").then(|| abi.to_string())
        })
        .collect();
    abis.sort();
    abis.dedup();
    info.native_abis = abis;
    let img = match (want_icon, icon_ref, res.as_ref()) {
        (true, Some(id), Some(r)) => {
            let mut rd = icon::Renderer::new(&mut zip, r);
            rd.app_icon(id, 256).map(|p| icon::to_rgba(&p))
        }
        _ => None,
    };
    Ok((info, img))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitKind {
    Abi,
    Density(u32),
    Lang,
    Feature,
}

fn classify(split: &str) -> (String, String, SplitKind) {
    let (group, token) = match split.rfind("config.") {
        Some(i) => (split[..i].trim_end_matches('.').to_string(), split[i + 7..].to_string()),
        None => return (split.to_string(), String::new(), SplitKind::Feature),
    };
    let kind = match token.as_str() {
        "arm64_v8a" | "armeabi_v7a" | "armeabi" | "x86" | "x86_64" | "mips" | "mips64" | "riscv64" => SplitKind::Abi,
        "ldpi" => SplitKind::Density(120),
        "mdpi" => SplitKind::Density(160),
        "tvdpi" => SplitKind::Density(213),
        "hdpi" => SplitKind::Density(240),
        "xhdpi" => SplitKind::Density(320),
        "xxhdpi" => SplitKind::Density(480),
        "xxxhdpi" => SplitKind::Density(640),
        t if t.len() <= 3 || t.contains('_') && t.len() <= 7 => SplitKind::Lang,
        _ => SplitKind::Feature,
    };
    (group, token, kind)
}

/// Picks the splits to install for a device with `abis` (preference order), `density` and
/// `langs`. Returns indices into `splits`.
pub fn select_splits(splits: &[String], abis: &[String], density: u32, langs: &[String]) -> Vec<usize> {
    use std::collections::BTreeMap;
    let mut chosen = Vec::new();
    let mut by_group: BTreeMap<String, Vec<(usize, String, SplitKind)>> = BTreeMap::new();
    for (i, s) in splits.iter().enumerate() {
        let (g, t, k) = classify(s);
        if k == SplitKind::Feature {
            chosen.push(i);
        } else {
            by_group.entry(g).or_default().push((i, t, k));
        }
    }
    for items in by_group.values() {
        let abi_pref: Vec<String> = abis.iter().map(|a| a.replace('-', "_")).collect();
        if let Some(i) = abi_pref.iter().find_map(|a| items.iter().find(|(_, t, k)| *k == SplitKind::Abi && t == a)) {
            chosen.push(i.0);
        }
        let dens: Vec<(usize, u32)> =
            items.iter().filter_map(|(i, _, k)| if let SplitKind::Density(d) = k { Some((*i, *d)) } else { None }).collect();
        if let Some(best) = dens.iter().filter(|(_, d)| *d >= density).min_by_key(|(_, d)| *d).or_else(|| dens.iter().max_by_key(|(_, d)| *d)) {
            chosen.push(best.0);
        }
        for (i, t, k) in items {
            if *k == SplitKind::Lang && langs.iter().any(|l| t == l || t.starts_with(&format!("{l}_"))) {
                chosen.push(*i);
            }
        }
    }
    chosen.sort();
    chosen
}

pub struct InstallSet {
    pub info: ApkInfo,
    pub icon: Option<image::RgbaImage>,
    pub apks: Vec<PathBuf>,
    /// (host file, device path) expansion files to push before first launch.
    pub obbs: Vec<(PathBuf, String)>,
    temp: Option<PathBuf>,
}

impl Drop for InstallSet {
    fn drop(&mut self) {
        if let Some(t) = &self.temp {
            let _ = std::fs::remove_dir_all(t);
        }
    }
}

fn abi_ok(native: &[String], device: &[String]) -> bool {
    native.is_empty() || native.iter().any(|a| device.contains(a))
}

/// Prepares an install from an .apk or a split bundle (.apks/.xapk/.apkm/.zip).
pub fn prepare(path: &Path, device_abis: &[String], density: u32) -> Result<InstallSet> {
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(path)?))
        .with_context(|| format!("{} is not an APK or app bundle", path.display()))?;
    if zip.by_name("AndroidManifest.xml").is_ok() {
        drop(zip);
        let (info, icon) = inspect(path, true)?;
        if info.requires_splits {
            bail!("{} is a split app; install the full bundle (.apks/.xapk) instead of the base APK", info.package);
        }
        if !abi_ok(&info.native_abis, device_abis) {
            bail!(
                "{} only contains native code for {:?}; this Android runtime runs {:?}",
                info.package, info.native_abis, device_abis
            );
        }
        return Ok(InstallSet { info, icon, apks: vec![path.to_path_buf()], obbs: vec![], temp: None });
    }

    let temp = crate::paths::cache_dir().join(format!("bundle-{}-{}", std::process::id(), crate::logx::timestamp().replace([':', '.'], "")));
    std::fs::create_dir_all(&temp)?;
    let mut set = InstallSet { info: ApkInfo::default(), icon: None, apks: vec![], obbs: vec![], temp: Some(temp.clone()) };
    let mut apks: Vec<(PathBuf, ApkInfo)> = Vec::new();
    for i in 0..zip.len() {
        let mut e = zip.by_index(i)?;
        let Some(name) = e.enclosed_name() else { continue };
        let lower = name.to_string_lossy().to_lowercase().replace('\\', "/");
        let is_apk = lower.ends_with(".apk");
        let is_obb = lower.ends_with(".obb");
        if !(is_apk || is_obb) {
            continue;
        }
        let out = temp.join(format!("{i}_{}", name.file_name().and_then(|f| f.to_str()).unwrap_or("x")));
        let mut f = std::io::BufWriter::new(File::create(&out)?);
        std::io::copy(&mut e, &mut f)?;
        drop(f);
        if is_apk {
            let (info, _) = inspect(&out, false)?;
            apks.push((out, info));
        } else {
            // xapk layout: Android/obb/<package>/<file>.obb
            let rel = lower.trim_start_matches('/').to_string();
            let device = match rel.find("android/obb/") {
                Some(p) => format!("/sdcard/{}", &name.to_string_lossy().replace('\\', "/")[p..]),
                None => String::new(),
            };
            set.obbs.push((out, device));
        }
    }
    let base_idx = apks.iter().position(|(_, a)| a.split.is_none()).ok_or_else(|| anyhow!("bundle has no base APK"))?;
    let base_pkg = apks[base_idx].1.package.clone();
    apks.retain(|(_, a)| a.package == base_pkg);
    let base_idx = apks.iter().position(|(_, a)| a.split.is_none()).unwrap();
    let splits: Vec<String> = apks.iter().filter_map(|(_, a)| a.split.clone()).collect();
    let mut langs = vec![user_language()];
    if langs[0] != "en" {
        langs.push("en".into());
    }
    let picked = select_splits(&splits, device_abis, density, &langs);
    let split_paths: Vec<&(PathBuf, ApkInfo)> = apks.iter().filter(|(_, a)| a.split.is_some()).collect();

    let (base_path, _) = &apks[base_idx];
    let (mut info, icon) = inspect(base_path, true)?;
    let all_abis: Vec<String> = apks.iter().flat_map(|(_, a)| a.native_abis.clone()).collect();
    let has_abi_splits = splits.iter().any(|s| classify(s).2 == SplitKind::Abi);
    if has_abi_splits && !picked.iter().any(|&i| classify(&splits[i]).2 == SplitKind::Abi) {
        bail!("{} has no native code split for this Android runtime ({:?})", info.package, device_abis);
    }
    if !has_abi_splits && !abi_ok(&all_abis, device_abis) {
        bail!("{} only contains native code for {:?}; this Android runtime runs {:?}", info.package, all_abis, device_abis);
    }
    info.native_abis = all_abis;
    set.apks.push(base_path.clone());
    for i in picked {
        set.apks.push(split_paths[i].0.clone());
    }
    set.obbs.retain(|(_, d)| !d.is_empty());
    set.info = info;
    set.icon = icon;
    Ok(set)
}

/// Reads at most `max` bytes (guards against hostile zip bombs when parsing manifests).
pub fn read_limited(r: &mut impl Read, max: u64) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    r.take(max).read_to_end(&mut v)?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_model() {
        let m = axml::parse(&axml::tests::sample()).unwrap();
        let p = parse_manifest(&m, None, "en");
        assert_eq!(p.info.package, "com.x");
        assert_eq!(p.info.version_code, 7);
        assert_eq!(p.info.label, "x");
    }

    #[test]
    fn split_selection_prefers_native_abi_then_translation() {
        let s: Vec<String> = [
            "config.arm64_v8a",
            "config.x86_64",
            "config.xxhdpi",
            "config.xhdpi",
            "config.mdpi",
            "config.en",
            "config.fr",
            "feature_camera",
            "feature_camera.config.arm64_v8a",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let abis = vec!["x86_64".to_string(), "arm64-v8a".to_string()];
        let picked: Vec<&str> =
            select_splits(&s, &abis, 320, &["en".into()]).into_iter().map(|i| s[i].as_str()).collect();
        assert_eq!(picked, vec!["config.x86_64", "config.xhdpi", "config.en", "feature_camera", "feature_camera.config.arm64_v8a"]);
    }

    #[test]
    fn qualifies_component_names() {
        assert_eq!(qualify("com.a", ".Main"), "com.a.Main");
        assert_eq!(qualify("com.a", "Main"), "com.a.Main");
        assert_eq!(qualify("com.a", "org.b.Main"), "org.b.Main");
    }
}
