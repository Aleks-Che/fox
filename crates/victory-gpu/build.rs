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

/// How many forms compile at once: `VICTORY_DXC_JOBS` (clamped to 1..16), or at
/// most four workers by default. D3DCompile is lighter than dxc, but the cap
/// keeps the compilers' memory peak modest on a many-core host too.
fn parallel_jobs(value: Option<&str>, cores: usize) -> usize {
    if let Some(n) = value.and_then(|v| v.trim().parse::<usize>().ok()) {
        return n.clamp(1, 16);
    }
    cores.clamp(1, 4)
}

/// The order workers take the forms in: largest source first, so the longest
/// compilations never start last and run alone. Ties keep the forms' own order
/// (a stable sort), so the pool's work is deterministic.
fn largest_first(sizes: &[usize]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(sizes[i]));
    order
}

/// Writes `$OUT_DIR/precompiled.rs`: every form of [`shader_sources::forms`] with its key and bytes.
/// Empty where this host cannot compile them (not Windows); the run then compiles them itself.
fn precompile(here: &Path) {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-changed={}", here.join("src/shader_sources.rs").display());
    println!("cargo:rerun-if-env-changed=VICTORY_DXC_JOBS");
    let windows_target = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    let mut table = String::from("pub(crate) static PRECOMPILED: &[([u8; 32], &[u8])] = &[\n");
    if windows_target && cfg!(windows) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        let forms = shader_sources::forms();
        let sizes: Vec<usize> = forms.iter().map(|(source, ..)| source.len()).collect();
        let order = largest_first(&sizes);
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let workers =
            parallel_jobs(std::env::var("VICTORY_DXC_JOBS").ok().as_deref(), cores).min(order.len());
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::new());
        // D3DCompile (FXC) is thread-safe, and `compile` shares nothing between
        // calls: every worker owns its names and blobs.
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let slot = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&i) = order.get(slot) else { break };
                    let (source, entry, target) = &forms[i];
                    let bytes = compile(source, entry, target);
                    done.lock().unwrap().push((i, bytes));
                });
            }
        });
        // By the form's index, not the order the workers finished in: the file
        // is byte-for-byte what a serial pass writes, and the first failure
        // reported is the same one a serial pass would hit.
        let mut done = done.into_inner().unwrap();
        done.sort_by_key(|(i, _)| *i);
        for (i, bytes) in done {
            let (source, entry, target) = &forms[i];
            let bytes = bytes
                .unwrap_or_else(|e| panic!("our shader {entry} ({target}) does not compile: {e}"));
            let file = out.join(format!("form-{i}.bin"));
            std::fs::write(&file, &bytes).expect("write a compiled form");
            let key = shader_sources::form_key(source, entry, target);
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

// Named apart from the `tests` of `lockfile.rs`, which this file includes.
#[cfg(test)]
mod pool_tests {
    use super::{largest_first, parallel_jobs};

    #[test]
    fn jobs_come_from_the_env_clamped_and_trimmed() {
        assert_eq!(parallel_jobs(Some("1"), 8), 1);
        assert_eq!(parallel_jobs(Some("4"), 8), 4);
        assert_eq!(parallel_jobs(Some("16"), 8), 16);
        assert_eq!(parallel_jobs(Some(" 3 "), 8), 3);
        assert_eq!(parallel_jobs(Some("0"), 8), 1);
        assert_eq!(parallel_jobs(Some("99"), 8), 16);
    }

    #[test]
    fn jobs_fall_back_to_at_most_four_cores() {
        assert_eq!(parallel_jobs(None, 1), 1);
        assert_eq!(parallel_jobs(None, 2), 2);
        assert_eq!(parallel_jobs(None, 4), 4);
        assert_eq!(parallel_jobs(None, 32), 4);
        assert_eq!(parallel_jobs(None, 0), 1);
        assert_eq!(parallel_jobs(Some(""), 8), 4);
        assert_eq!(parallel_jobs(Some("junk"), 8), 4);
        assert_eq!(parallel_jobs(Some("-1"), 8), 4);
        assert_eq!(parallel_jobs(Some("4.0"), 8), 4);
    }

    #[test]
    fn largest_first_starts_the_longest_and_keeps_ties_in_order() {
        assert_eq!(largest_first(&[10, 900, 30, 900, 1]), vec![1, 3, 2, 0, 4]);
        assert_eq!(largest_first(&[]), Vec::<usize>::new());
        assert_eq!(largest_first(&[7]), vec![0]);
        // Every index exactly once, whatever the sizes.
        let sizes = [5, 1, 5, 2, 9, 0];
        let mut order = largest_first(&sizes);
        order.sort();
        assert_eq!(order, (0..sizes.len()).collect::<Vec<_>>());
    }
}
