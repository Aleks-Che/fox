//! Linker directives for `victory.exe`.
//!
//! Exports `D3D12SDKVersion` and `D3D12SDKPath` as PE data symbols so the
//! Windows `d3d12.dll` loader picks up the DirectX 12 Agility SDK runtime
//! (`D3D12\D3D12Core.dll`) placed next to `victory.exe`. This enables
//! Shader Model 6.6+, directly-indexed descriptor heaps, and `ID3D12Device8..13`
//! on Windows 10 (1909 `18363.1350+` / 2004-22H2 `19041.789+`) without
//! Developer Mode.
//!
//! `d3d12.dll` is delay-loaded on MSVC so `agility::init()` runs at the top of
//! `main()` before `d3d12.dll` reads `D3D12SDKVersion`: the same binary uses
//! `D3D12\D3D12Core.dll` when present (Windows 10 / staged Agility SDK) and
//! falls back cleanly to `System32\D3D12Core.dll` when absent (Windows 11).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    embed_version();
    let is_windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let is_msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if is_windows && is_msvc {
        println!("cargo:rustc-link-arg-bin=victory=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bin=victory=/EXPORT:D3D12SDKPath,DATA");
        println!("cargo:rustc-link-arg-bin=victory=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bin=victory=delayimp.lib");
        println!("cargo:rustc-link-arg-bin=victory=/NOIMPLIB");
        println!("cargo:rustc-link-arg-bin=victory=/NOEXP");
    } else if is_windows {
        let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
        let def = std::path::Path::new(&out).join("victory-exports.def");
        std::fs::write(&def, "EXPORTS\nD3D12SDKVersion DATA\nD3D12SDKPath DATA\n")
            .expect("write victory-exports.def");
        println!("cargo:rustc-link-arg-bin=victory={}", def.display());
    }
}

/// Build identification for `victory --version`: package version plus the git
/// revision and its commit date (same scheme as the launcher). The semantic
/// version stays the workspace's so the shader-cache fingerprint does not move;
/// the git revision tells two builds of the same version apart.
fn embed_version() {
    use std::process::Command;
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    println!("cargo:rustc-env=VICTORY_VERSION={version}");
    let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default())
        .join("..")
        .join("..");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).current_dir(&root).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (!s.is_empty()).then_some(s)
    };
    let commit = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let date = git(&["log", "-1", "--format=%cs"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=VICTORY_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=VICTORY_GIT_DATE={date}");
    for rel in [".git/HEAD", ".git/logs/HEAD"] {
        let p = root.join(rel);
        if p.exists() {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
}
