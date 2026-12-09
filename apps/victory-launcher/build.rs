use std::path::PathBuf;
use std::process::Command;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Embed a ComCtl32 v6 manifest into `.rsrc` so native Win32 controls
        // render with modern Windows 10/11 visual styles instead of classic 95 controls.
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
    embed_version();
}

/// Build identification shown in the launcher window: the package version plus
/// the git revision it was built from and that revision's commit date. The
/// semantic version is left as the workspace's (bumping it would move the
/// shader-cache fingerprint); the git revision is what tells two builds of the
/// same version apart. Falls back to `unknown` outside a git checkout.
fn embed_version() {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    println!("cargo:rustc-env=VICTORY_VERSION={version}");

    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default())
        .join("..")
        .join("..");
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .ok()?;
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

    // Re-run when the revision moves: HEAD (branch switch) and the reflog
    // (every commit/checkout on the current branch). Outside a checkout these
    // paths do not exist and the values stay `unknown`.
    for rel in [".git/HEAD", ".git/logs/HEAD"] {
        let p = root.join(rel);
        if p.exists() {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
}
