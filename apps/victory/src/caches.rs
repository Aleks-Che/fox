//! `victory caches`: the shader translations of other builds in the cache folder, and with
//! `--delete` their removal (the launcher's "Clear old caches" asks first).
//!
//! Each translator keeps its entries in a folder of its own under `shaders`
//! (`t-` and its fingerprint, `shader_cache::translator_stamp`). What is another's: the other `t-`
//! folders, the two-hex-digit folders of the builds before the stamp (every entry of theirs was
//! keyed by a translator that is not this one: such entries are never read again), and temporary
//! files a stopped write left. Nothing else is touched: not this build's folder, not `pipelines`
//! (the host library is rebuilt from what runs use, `VICTORY_LIBRARY_REBUILD`), not the patched
//! images, and never the data folder, where the saves are.
//!
//! The lines it prints, for the launcher:
//! `current <stamp>`, then `other <bytes> <name>` for each, then `total <bytes> <count>`, and with
//! `--delete` `deleted <bytes> <count>` (and `kept <name> <why>` for one that would not go).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

/// Whether `name` (a folder or file directly in `shaders`) is another build's.
fn others(name: &str, current: &str, dir: bool) -> bool {
    if dir {
        (name.starts_with("t-") && name != current)
            || (name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()))
    } else {
        name.starts_with(".tmp-")
    }
}

/// Bytes under `path`, links not followed.
fn bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path).into_iter().flatten().flatten().map(|e| bytes(&e.path())).sum()
}

/// Whether `path` is a link or junction (a reparse point): never followed or removed through.
#[cfg(windows)]
fn reparse(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub fn run(delete: bool) -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let root = cfg.cache_subdir("shaders")?;
    let current = victory_hle::modules::d3d12x::translator_stamp();
    println!("current {current}");
    // The saves live in the data folder: refuse a cache folder that is it or holds it.
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (cache, data) = (canon(&cfg.cache_dir), canon(&cfg.data_dir));
    ensure!(
        !data.starts_with(&cache) && !cache.starts_with(&data),
        "the cache folder {} and the data folder {} overlap: nothing is removed",
        cache.display(),
        data.display()
    );
    let Ok(entries) = std::fs::read_dir(&root) else {
        println!("total 0 0");
        return Ok(());
    };
    let mut found: Vec<(PathBuf, String, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
        if reparse(&meta) || !others(&name, &current, meta.is_dir()) {
            continue;
        }
        let size = bytes(&entry.path());
        println!("other {size} {name}");
        found.push((entry.path(), name, size));
    }
    let total: u64 = found.iter().map(|f| f.2).sum();
    println!("total {total} {}", found.len());
    if !delete {
        return Ok(());
    }
    let (mut freed, mut gone) = (0u64, 0usize);
    for (path, name, size) in found {
        // (Directly in `shaders`, as listed: checked again before it goes.)
        if path.parent() != Some(root.as_path()) || name == current {
            println!("kept {name} not where it was listed");
            continue;
        }
        let removed = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        match removed.with_context(|| format!("removing {}", path.display())) {
            Ok(()) => {
                freed += size;
                gone += 1;
            }
            // (In use by a running build, or read only: left, the rest goes on.)
            Err(e) => println!("kept {name} {e:#}"),
        }
    }
    println!("deleted {freed} {gone}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::others;

    #[test]
    fn only_other_builds_folders_and_stopped_writes() {
        let current = "t-0123456789abcdef";
        assert!(others("t-fedcba9876543210", current, true));
        assert!(!others(current, current, true));
        // The builds before the stamp: entries in two-hex-digit folders.
        assert!(others("3f", current, true));
        assert!(!others("3g", current, true));
        assert!(!others("pipelines", current, true));
        assert!(!others("abc", current, true));
        assert!(others(".tmp-1234-5", current, false));
        assert!(!others("t-fedcba9876543210", current, false));
        assert!(!others("notes.txt", current, false));
    }
}
