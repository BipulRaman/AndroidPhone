use std::path::{Path, PathBuf};
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Vendored protoc keeps the build self-contained on any Windows PC.
    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    // SAFETY: build scripts are single-threaded at this point.
    unsafe { std::env::set_var("PROTOC", protoc) };
    tonic_prost_build::configure()
        .build_server(false)
        .compile_protos(
            &["proto/emulator_controller.proto", "proto/snapshot_service.proto"],
            &["proto"],
        )?;
    println!("cargo:rerun-if-changed=proto");
    resources()?;
    Ok(())
}

/// The program's icon, application manifest (common controls 6, per-monitor DPI awareness,
/// "as invoker") and version information, compiled with windres when it is available. Without
/// it the program still builds and works (it draws its icon and activates common controls 6
/// at runtime), but Explorer shows a generic icon and no version.
fn resources() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-env-changed=WINDRES");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("gnu") {
        println!("cargo:warning=no resources: only the windows-gnu toolchain is set up to embed them");
        return Ok(());
    }
    let Some(windres) = find_windres() else {
        println!("cargo:warning=windres not found (install MSYS2 mingw-w64 binutils or set WINDRES): the program gets no icon or version resources");
        return Ok(());
    };
    let assets = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("assets");
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    let version = std::env::var("CARGO_PKG_VERSION")?;
    let nums: Vec<u16> = version.split(['.', '-']).take(3).map(|p| p.parse().unwrap_or(0)).collect();
    let (a, b, c) = (nums.first().copied().unwrap_or(0), nums.get(1).copied().unwrap_or(0), nums.get(2).copied().unwrap_or(0));
    let manifest = std::fs::read_to_string(assets.join("droidport.manifest"))?.replace("@VERSION@", &format!("{a}.{b}.{c}.0"));
    std::fs::write(out.join("droidport.manifest"), manifest)?;
    let fwd = |p: &Path| p.display().to_string().replace('\\', "/");
    let rc = format!(
        r#"1 ICON "{icon}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {a},{b},{c},0
PRODUCTVERSION {a},{b},{c},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Droidport"
      VALUE "FileDescription", "Droidport - Android phone and apps on Windows"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "Droidport"
      VALUE "LegalCopyright", "Apache License 2.0"
      VALUE "OriginalFilename", "Droidport.exe"
      VALUE "ProductName", "Droidport"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = fwd(&assets.join("droidport.ico")),
        manifest = fwd(&out.join("droidport.manifest")),
    );
    let rc_path = out.join("droidport.rc");
    std::fs::write(&rc_path, rc)?;
    let obj = out.join("droidport-res.o");
    let status = Command::new(&windres)
        .args(["--input-format=rc", "--output-format=coff", "-i"])
        .arg(&rc_path)
        .arg("-o")
        .arg(&obj)
        .status()?;
    if !status.success() {
        return Err(format!("{windres} failed on {}", rc_path.display()).into());
    }
    println!("cargo:rustc-link-arg-bins={}", obj.display());
    Ok(())
}

fn find_windres() -> Option<String> {
    let candidates = std::env::var("WINDRES").into_iter().chain(["windres".to_string(), "x86_64-w64-mingw32-windres".to_string()]);
    candidates.into_iter().find(|c| Command::new(c).arg("--version").output().is_ok_and(|o| o.status.success()))
}
