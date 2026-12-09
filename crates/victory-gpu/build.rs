//! Fingerprints the shader translator, so that cached translations
//! (`src/shader_cache.rs`) last until the translator itself changes and not
//! only until the next build of anything. Of the workspace's `Cargo.lock` only
//! the packages the translator is built from count (`lockfile.rs`): a
//! dependency added anywhere else no longer makes every player translate
//! every shader again.

include!("lockfile.rs");

use std::path::{Path, PathBuf};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn main() {
    let here = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let crates = here.join("..");
    let root = crates.join("..");
    // The translator, what it is built from, and the form entries are kept in.
    let mut all = vec![
        crates.join("victory-shader/Cargo.toml"),
        here.join("src/shader_cache.rs"),
        root.join("rust-toolchain.toml"),
    ];
    let source = crates.join("victory-shader/src");
    println!("cargo:rerun-if-changed={}", source.display());
    files(&source, &mut all);
    all.sort();
    let mut hash = blake3::Hasher::new();
    for path in &all {
        println!("cargo:rerun-if-changed={}", path.display());
        // Names and line endings as they are in every checkout.
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let bytes: Vec<u8> = std::fs::read(path)
            .unwrap_or_default()
            .into_iter()
            .filter(|&b| b != 13)
            .collect();
        hash.update(name.as_bytes());
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    // The packages the translator is built from, from the lock file.
    let lock_path = root.join("Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock_path.display());
    println!("cargo:rerun-if-changed=lockfile.rs");
    let lock = std::fs::read_to_string(&lock_path)
        .unwrap_or_default()
        .replace('\r', "");
    let packages = built_from(&lock, "victory-shader");
    hash.update(b"Cargo.lock: the translator's packages");
    hash.update(&(packages.len() as u64).to_le_bytes());
    hash.update(packages.as_bytes());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=VICTORY_TRANSLATOR={}", hash.finalize().to_hex());
    precompile(&here);
}

// Our own HLSL programs (`src/shader_sources.rs`), compiled here with the same compiler and flags as
// at run time (`host::compile`), so the run needs no compiler of the system (issue #407).
#[allow(dead_code)]
mod shader_sources {
    include!("src/shader_sources.rs");
}

/// Writes `$OUT_DIR/precompiled.rs`: every form of [`shader_sources::forms`] with its key and bytes.
/// Empty where this host cannot compile them (not Windows); the run then compiles them itself.
fn precompile(here: &Path) {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed={}", here.join("src/shader_sources.rs").display());
    let windows_target = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    let mut table = String::from("pub(crate) static PRECOMPILED: &[([u8; 32], &[u8])] = &[\n");
    if windows_target && cfg!(windows) {
        for (i, (source, entry, target)) in shader_sources::forms().into_iter().enumerate() {
            let bytes = compile(&source, entry, target)
                .unwrap_or_else(|e| panic!("our shader {entry} ({target}) does not compile: {e}"));
            let file = out.join(format!("form-{i}.bin"));
            std::fs::write(&file, &bytes).expect("write a compiled form");
            let key = shader_sources::form_key(&source, entry, target);
            table.push_str(&format!(
                "    ({key:?}, include_bytes!({:?})),\n",
                file.display().to_string()
            ));
        }
    }
    table.push_str("];\n");
    std::fs::write(out.join("precompiled.rs"), table).expect("write precompiled.rs");
}

#[cfg(windows)]
fn compile(source: &str, entry: &str, target: &str) -> Result<Vec<u8>, String> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let entry_c = std::ffi::CString::new(entry).map_err(|e| e.to_string())?;
    let target_c = std::ffi::CString::new(target).map_err(|e| e.to_string())?;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("victory"),
            None,
            None,
            windows::core::PCSTR(entry_c.as_ptr().cast()),
            windows::core::PCSTR(target_c.as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    let blob_bytes = |b: &ID3DBlob| {
        // SAFETY: the blob's own bytes.
        unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec() }
    };
    if let Err(e) = compiled {
        let text = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(&blob_bytes(b)).into_owned())
            .unwrap_or_default();
        return Err(format!("{e}: {text}"));
    }
    code.as_ref().map(blob_bytes).ok_or_else(|| "no code".to_owned())
}

#[cfg(not(windows))]
fn compile(_: &str, _: &str, _: &str) -> Result<Vec<u8>, String> {
    Err("not a Windows host".to_owned())
}
