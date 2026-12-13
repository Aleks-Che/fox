//! XGameSave: the user's game saves, kept on the host under the title's
//! data directory, next to persistent local storage (`runtime::Title::
//! saves`), never in the cache. A provider is a folder per user and
//! service configuration, a container a folder in it.
//!
//! An update is all or nothing, as documented: each one writes a complete
//! new version of the container (`v<N>.new/`, unchanged blobs hard-linked
//! from the previous version), flushed to disk, and one directory rename
//! commits it (`v<N>`); the highest committed version is the container.
//! A crash leaves the old version or the new one, never a mix; leftovers
//! are removed on sight. Deleting a container renames it away first.
//!
//! Names are exact: a version's `manifest` holds the container's name, its
//! display name and the blob names (blob `i` is the file `i`), so case,
//! characters the host forbids, reserved device names and length never
//! reach a file name. A container's folder is its name made safe (and
//! shortened) plus a hash of the exact name, so names differing only in
//! case get different folders. Offline there is no cloud copy, so nothing
//! ever needs a sync.
//!
//! Async background saves (`Order`), on-disk `layout` validation (`#886`,
//! `#528`), privacy-safe diagnostics (`#942`), and legacy quarantine ported
//! from VODKA v0.7.0 (`crates/larp-hle/src/modules/xgamesave.rs`,
//! GPL-3.0-or-later).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CString, c_char, c_void};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use super::xasync::{self, AsyncBlock, E_INVALIDARG};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, text,
};
use super::{storage, xuser};
use crate::runtime;

pub mod layout;
mod order;
#[cfg(test)]
mod async_tests;

use layout::{
    BLOB_COUNT, MANIFEST, QUOTA, container_dir, file_name, legacy_name, linked, manifest,
    version_number,
};

pub const PROVIDER: Guid = Guid::new(
    0x704c_3f58,
    0xe629,
    0x4cc2,
    [0xb1, 0x97, 0x30, 0x51, 0x1b, 0x99, 0x6f, 0xe2],
);
/// As the title (2026) asks for it; every slot it calls takes
/// the public API's arguments in the same order as under the provider's
/// own id (older titles).
pub const IID_2026: Guid = Guid::new(
    0x1bff_f3af,
    0xf14a,
    0x40a3,
    [0x8e, 0x35, 0x9a, 0xda, 0x90, 0x65, 0x93, 0xf9],
);

pub static OBJECT: Object = Object::new("game save", &VTABLE);
pub const INTERFACES: &[Interface] =
    &[(PROVIDER, PROVIDER, &OBJECT), (PROVIDER, IID_2026, &OBJECT)];

// The public API's error codes.
pub const INVALID_CONTAINER_NAME: HRESULT = 0x8083_0001_u32 as i32;
pub const NO_ACCESS: HRESULT = 0x8083_0002_u32 as i32;
pub const OUT_OF_LOCAL_STORAGE: HRESULT = 0x8083_0003_u32 as i32;
pub const UPDATE_TOO_BIG: HRESULT = 0x8083_0005_u32 as i32;
pub const QUOTA_EXCEEDED: HRESULT = 0x8083_0006_u32 as i32;
pub const BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
pub const BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

/// What one update may write in all, as documented.
const MAX_UPDATE: usize = 16 << 20;
static SAVES: LazyLock<Arc<order::Order>> = LazyLock::new(Arc::default);

fn saves_lock() -> order::Turn<'static> {
    SAVES.enter()
}

/// Wait up to 3 seconds for already-accepted save commits during a console
/// control event, leaving admission open in case a later handler keeps running.
pub fn flush_on_console_event() {
    if !SAVES.flush(std::time::Duration::from_secs(3)) {
        tracing::warn!("game save: console close timed out waiting for pending updates");
    }
}

/// Allow accepted commits a shared grace period across orderly exit paths.
/// A stalled writer can leave a `.new` directory. The previous committed
/// version stays readable until the atomic rename publishes its replacement.
pub fn shutdown() {
    const GRACE: std::time::Duration = std::time::Duration::from_secs(3);
    if !SAVES.shutdown(GRACE) {
        tracing::warn!(
            operation = "shutdown",
            category = "commit_timeout",
            "game save: shutdown grace expired, pending updates may be lost"
        );
    }
}

// Discovery and quota checks can revisit the same bad slot on every poll.
// Warn once per failure site. Only log fixed labels, ErrorKind and public codes (#942).
macro_rules! save_warning {
    ($operation:literal, $category:expr $(, $hr:expr)?) => {{
        use std::sync::atomic::{AtomicBool, Ordering};
        static REPORTED: AtomicBool = AtomicBool::new(false);
        if !REPORTED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                operation = $operation,
                category = %$category,
                $(hresult = format_args!("0x{:08X}", $hr as u32),)?
                "game save: operation failed"
            );
        }
    }};
}

/// Documented: the path part (up to the last `/`) letters, digits, `_` and
/// `/`; the file part letters, digits, `_`, `.` and `-`, not empty, not
/// ending in `.`, no `..`; 256 characters at most.
fn valid_container(name: &str) -> bool {
    let (path, file) = name.rsplit_once('/').unwrap_or(("", name));
    name.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
        && !file.is_empty()
        && !file.ends_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A committed version of a container.
struct Version {
    dir: PathBuf,
    /// Includes occupied newer numbers whose version could not be read.
    highest: u64,
    name: String,
    display: String,
    /// Blob names; blob `i` is the file `i`.
    blobs: Vec<String>,
    blob_sizes: Vec<u64>,
}

impl Version {
    fn blob(&self, i: usize) -> PathBuf {
        self.dir.join(i.to_string())
    }

    fn summary(self) -> Summary {
        Summary {
            dir: self.dir,
            name: self.name,
            display: self.display,
            count: self.blobs.len() as u32,
            bytes: self.blob_sizes.iter().sum(),
        }
    }

    fn replaced_bytes(&self, changes: &[(String, Option<Vec<u8>>)]) -> u64 {
        self.blobs
            .iter()
            .zip(&self.blob_sizes)
            .filter(|(n, _)| changes.iter().any(|(c, _)| c == *n))
            .map(|(_, size)| size)
            .sum()
    }
}

// Only the current container's blob list needs to be resident during a scan.
struct Summary {
    dir: PathBuf,
    name: String,
    display: String,
    count: u32,
    bytes: u64,
}

/// Recovery rule: establish a readable version before pruning any older one.
/// A broken newer directory keeps its number, not its priority.
fn current(dir: &Path) -> std::io::Result<Option<Version>> {
    let mut committed = Vec::new();
    let mut highest = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if let Some(n) = version_number(&file) {
            highest = highest.max(n);
            if entry.file_type()?.is_dir() {
                committed.push(n);
            }
        } else if file.strip_suffix(".new").and_then(version_number).is_some() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    committed.sort_unstable_by(|a, b| b.cmp(a));
    for (i, number) in committed.iter().enumerate() {
        let path = dir.join(format!("v{number}"));
        let Some(layout::Manifest {
            name,
            display,
            blobs,
            blob_sizes,
        }) = layout::complete_manifest(&path)?
        else {
            continue;
        };
        for old in &committed[i + 1..] {
            let _ = std::fs::remove_dir_all(dir.join(format!("v{old}")));
        }
        return Ok(Some(Version {
            dir: path,
            highest,
            name,
            display,
            blobs,
            blob_sizes,
        }));
    }
    if highest == 0 {
        Ok(None)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no complete committed save version",
        ))
    }
}

/// The version of container `name` in `dir`; none for a missing container
/// or another name that hashes alike.
fn current_named(dir: &Path, name: &str) -> std::io::Result<Option<Version>> {
    match current(dir) {
        Ok(v) => Ok(v.filter(|v| v.name == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Where a crash test stops the process (test builds only).
fn step() {
    #[cfg(test)]
    tests::crash_point();
}

/// A blob of a new version: new data, or the previous version's file.
enum Source<'a> {
    Data(&'a [u8]),
    Kept(PathBuf),
}

/// Writes version `number` of the container in `dir` and commits it.
fn commit(
    dir: &Path,
    number: u64,
    name: &str,
    display: &str,
    blobs: &[(&str, Source<'_>)],
) -> std::io::Result<()> {
    let staged = dir.join(format!("v{number}.new"));
    if staged.exists() {
        std::fs::remove_dir_all(&staged)?;
    }
    std::fs::create_dir_all(&staged)?;
    let write = |path: PathBuf, data: &[u8]| -> std::io::Result<()> {
        let mut file = std::fs::File::create(path)?;
        file.write_all(data)?;
        file.sync_all()
    };
    for (i, (_, source)) in blobs.iter().enumerate() {
        let path = staged.join(i.to_string());
        match source {
            Source::Data(data) => write(path, data)?,
            // Files are never changed in place, so sharing one is safe.
            Source::Kept(from) => {
                std::fs::hard_link(from, &path).or_else(|_| copy_flushed(from, &path))?
            }
        }
        step();
    }
    let names: Vec<&str> = blobs.iter().map(|(n, _)| *n).collect();
    write(staged.join(BLOB_COUNT), &(names.len() as u32).to_le_bytes())?;
    step();
    write(staged.join(MANIFEST), &manifest(name, display, &names))?;
    step();
    std::fs::rename(&staged, dir.join(format!("v{number}")))?;
    step();
    Ok(())
}

// As with a new blob, flush an independent copy before committing it: the
// previous version may be removed immediately on a volume without hard links.
fn copy_flushed(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::File::create_new(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()
}

fn versioned_folder(file: &str) -> bool {
    file.rsplit_once('~').is_some_and(|(_, suffix)| {
        suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// The containers under a provider's root, by exact name; containers in
/// the old one-file-per-blob layout are converted first.
/// Keep the validated totals for this locked operation. Reopening every
/// manifest and blob for quota calculations can hold up a waiting frame.
fn summaries(root: &Path) -> Vec<Summary> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            save_warning!("scan_provider", e.kind());
            return out;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                save_warning!("scan_provider_entry", e.kind());
                continue;
            }
        };
        let path = entry.path();
        let file = entry.file_name().to_string_lossy().into_owned();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && !linked(&m)) {
            continue;
        }
        if file.strip_suffix(".gone").is_some_and(versioned_folder) {
            let _ = std::fs::remove_dir_all(&path);
        } else if versioned_folder(&file) {
            match current(&path) {
                Ok(Some(v)) => out.push(v.summary()),
                Ok(None) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => save_warning!("discover_container", e.kind()),
            }
        } else if let Some(name) = legacy_name(&file) {
            match migrate(root, &name, &path) {
                Ok(Some(dir)) => match current_named(&dir, &name) {
                    Ok(Some(v)) => out.push(v.summary()),
                    Ok(None) => {}
                    Err(e) => save_warning!("recheck_container", e.kind()),
                },
                Ok(None) => {}
                Err(e) => save_warning!("migrate_legacy", e.kind()),
            }
        }
    }
    // A directory created during migration can also appear in read_dir.
    out.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.dir.parent().cmp(&b.dir.parent()))
    });
    out.dedup_by(|a, b| a.name == b.name && a.dir.parent() == b.dir.parent());
    out
}

/// Convert an old save only if every blob and its optional display name are
/// readable. An existing committed save is not proof that these are its files.
fn migrate(root: &Path, name: &str, old: &Path) -> std::io::Result<Option<PathBuf>> {
    use std::fs;
    use std::io::{Error, ErrorKind};

    let dir = container_dir(root, name);
    if dir.try_exists()? && (linked(&fs::symlink_metadata(&dir)?) || current(&dir)?.is_some()) {
        return Ok(None);
    }
    let legacy = layout::legacy_contents(old)?;
    if legacy.blobs.is_empty() {
        return Ok(None); // Leftover files like save.bak must not recreate a deleted slot.
    }
    let display = legacy.display;
    let display_path = old.join(".display");
    let mut blobs = Vec::with_capacity(legacy.blobs.len());
    for (blob, path, size) in legacy.blobs {
        let data = fs::read(&path)?;
        if data.len() as u64 != size {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "legacy blob changed while reading",
            ));
        }
        blobs.push((blob, path, data));
    }
    let sources: Vec<_> = blobs
        .iter()
        .map(|(n, _, data)| (n.as_str(), Source::Data(data)))
        .collect();
    commit(&dir, 1, name, display.as_deref().unwrap_or(""), &sources)?;

    // Never recursively remove a legacy folder. Leave unrelated files and any
    // input that changed while writing the new version in the original place.
    for (_, path, data) in blobs {
        if fs::read(&path).is_ok_and(|bytes| bytes == data) {
            let _ = fs::remove_file(path);
        }
    }
    if let Some(display) = display
        && fs::read_to_string(&display_path).is_ok_and(|s| s == display)
    {
        let _ = fs::remove_file(display_path);
    }
    let _ = fs::remove_dir(old);
    Ok(Some(dir))
}

fn used_bytes(root: &Path) -> u64 {
    summaries(root).iter().map(|v| v.bytes).sum()
}

struct Provider {
    root: PathBuf,
}
struct Container {
    name: String,
    dir: PathBuf,
}
// An opaque update handle owns an Arc. Submit retains an immutable snapshot
// in O(1); only changing a still-in-flight update needs a private copy.
#[derive(Clone)]
struct Update {
    name: String,
    dir: PathBuf,
    display: Option<String>,
    /// Blob writes (`Some`) and deletions (`None`), in order.
    changes: Vec<(String, Option<Vec<u8>>)>,
}

/// A handle we gave out.
fn get<'a, T>(handle: *const T) -> Option<&'a T> {
    // SAFETY: handles are boxes we created and the title has not closed.
    unsafe { handle.as_ref() }
}
fn give<T>(value: T) -> *mut T {
    Box::into_raw(Box::new(value))
}
fn take<T>(handle: *mut T) {
    if !handle.is_null() {
        // SAFETY: as in `get`; closing ends the handle.
        drop(unsafe { Box::from_raw(handle) });
    }
}

impl Provider {
    /// The provider for the only user and `config` (the service
    /// configuration id), under `saves`. An empty id names no
    /// configuration, like none: as a folder name it would be the user's
    /// folder itself, where the other configurations' folders are.
    fn open(saves: &Path, config: Option<&str>) -> Result<Provider, HRESULT> {
        let config = config.filter(|c| !c.is_empty()).unwrap_or("default");
        let root = saves
            .join(format!("{:016X}", xuser::XUID))
            .join(file_name(config));
        std::fs::create_dir_all(&root).map_err(|e| {
            save_warning!("create_provider", e.kind(), NO_ACCESS);
            NO_ACCESS
        })?;
        let _saves = saves_lock();
        summaries(&root); // converts old containers now
        Ok(Provider { root })
    }

    fn remaining(&self) -> u64 {
        let _saves = saves_lock();
        remaining(&self.root)
    }

    fn container(&self, name: &str) -> Container {
        Container {
            name: name.to_owned(),
            dir: container_dir(&self.root, name),
        }
    }
}

fn disk_free(root: &Path) -> u64 {
    let free = storage::disk_free(root);
    if free == u64::MAX {
        save_warning!("query_disk_space", "unknown");
    }
    free
}

/// Quota left under a provider's root, or less if the host disk is fuller.
fn remaining(root: &Path) -> u64 {
    QUOTA
        .saturating_sub(used_bytes(root))
        .min(disk_free(root))
}

fn no_room_check(written: u64, replaced: u64, used: u64, free: u64) -> Option<HRESULT> {
    if written > QUOTA.saturating_sub(used) + replaced {
        Some(QUOTA_EXCEEDED)
    } else if written > free {
        Some(OUT_OF_LOCAL_STORAGE)
    } else {
        None
    }
}

/// Why an update writing `written` bytes, `replaced` of them over blobs it
/// replaces, does not fit: past the per-user quota (`used` bytes kept), or
/// past the host disk's `free` bytes, which is not the user's quota (the
/// new version is written before the old one goes, so nothing it replaces
/// counts there).
fn no_room(written: u64, replaced: u64, used: u64, free: u64) -> Option<HRESULT> {
    match no_room_check(written, replaced, used, free) {
        Some(QUOTA_EXCEEDED) => {
            save_warning!("submit_update", "quota_exceeded", QUOTA_EXCEEDED);
            Some(QUOTA_EXCEEDED)
        }
        Some(OUT_OF_LOCAL_STORAGE) => {
            save_warning!(
                "submit_update",
                "insufficient_disk_space",
                OUT_OF_LOCAL_STORAGE
            );
            Some(OUT_OF_LOCAL_STORAGE)
        }
        other => other,
    }
}

macro_rules! io_error {
    ($operation:literal, $e:ident) => {{
        let hr = if $e.kind() == std::io::ErrorKind::StorageFull {
            OUT_OF_LOCAL_STORAGE
        } else {
            NO_ACCESS
        };
        save_warning!($operation, $e.kind(), hr);
        hr
    }};
}

impl Update {
    #[cfg(test)]
    fn submit(&self) -> HRESULT {
        self.apply(saves_lock())
    }

    /// Apply as one new version. Returning releases the turn before
    /// publishing status, which can run title code immediately.
    fn apply(&self, _turn: order::Turn<'_>) -> HRESULT {
        let mut current = match current(&self.dir) {
            Ok(v) => v,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return io_error!("load_update_base", e),
        };
        // A temporary failure at provider open must not let a partial update
        // establish a new, empty base that shadows the unresolved legacy save.
        if current.is_none()
            && let Some(root) = self.dir.parent()
        {
            let legacy = match legacy_dir(root, &self.name) {
                Ok(path) => path,
                Err(e) => return io_error!("find_legacy", e),
            };
            if let Some(old) = legacy {
                match migrate(root, &self.name, &old) {
                    Ok(Some(dir)) => match current_named(&dir, &self.name) {
                        Ok(Some(v)) => current = Some(v),
                        _ => return NO_ACCESS,
                    },
                    Ok(None) => {}
                    Err(e) => return io_error!("migrate_update_base", e),
                }
            }
        }
        if current.as_ref().is_some_and(|v| v.name != self.name) {
            // Another container's name hashes alike: never mix the two.
            return NO_ACCESS;
        }
        // The blobs after the update: name → new data or the kept file.
        let mut blobs: Vec<(&str, Source<'_>)> = current
            .iter()
            .flat_map(|v| {
                let kept = v.blobs.iter().enumerate();
                kept.map(|(i, n)| (n.as_str(), Source::Kept(v.blob(i))))
            })
            .collect();
        for (name, data) in &self.changes {
            blobs.retain(|(n, _)| n != name);
            if let Some(data) = data {
                blobs.push((name, Source::Data(data)));
            }
        }
        blobs.sort_by(|a, b| a.0.cmp(b.0));
        let written: usize = blobs
            .iter()
            .map(|(_, s)| match s {
                Source::Data(d) => d.len(),
                Source::Kept(_) => 0,
            })
            .sum();
        if written > MAX_UPDATE {
            save_warning!("submit_update", "update_too_big", UPDATE_TOO_BIG);
            return UPDATE_TOO_BIG;
        }
        let replaced = current
            .as_ref()
            .map_or(0, |v| v.replaced_bytes(&self.changes));
        let root = self.dir.parent().unwrap_or(&self.dir);
        let free = disk_free(root);
        if let Some(hr) = no_room(written as u64, replaced, used_bytes(root), free) {
            return hr;
        }
        let display = self.display.as_deref();
        let display = display.or(current.as_ref().map(|v| v.display.as_str()));
        let Some(number) = current
            .as_ref()
            .map_or(Some(1), |v| v.highest.checked_add(1))
        else {
            return NO_ACCESS;
        };
        if let Err(e) = commit(&self.dir, number, &self.name, display.unwrap_or(""), &blobs) {
            return io_error!("commit_update", e);
        }
        // The old version is garbage now; a crash here leaves it for later.
        if let Some(old) = &current {
            let _ = std::fs::remove_dir_all(&old.dir);
            step();
        }
        S_OK
    }
}

/// Do not construct `root.join(file_name(name))`: a valid new name may exceed
/// the old filesystem component limit, and a case-insensitive lookup could
/// consume a different slot. Only a missing provider or no exact match is absent.
fn legacy_dir(root: &Path, name: &str) -> std::io::Result<Option<PathBuf>> {
    use std::io::{Error, ErrorKind};
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut matched = None;
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().and_then(legacy_name).as_deref() != Some(name) {
            continue;
        }
        let meta = entry.metadata()?;
        if linked(&meta) || !meta.is_dir() || matched.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "invalid or ambiguous legacy save folder",
            ));
        }
        matched = Some(entry.path());
    }
    Ok(matched)
}

/// A conflicting old slot or a blob left after incomplete cleanup must not
/// become the live save again when the versioned slot is deleted. Keep the
/// whole old folder recoverable under a name ignored by both save scanners.
/// This happens first: a failed rename cannot lose the committed version.
fn quarantine_legacy(root: &Path, name: &str, dir: &Path) -> std::io::Result<()> {
    use std::fs;
    use std::io::ErrorKind;

    let Some(old) = legacy_dir(root, name)? else {
        return Ok(());
    };
    let mut has_blob = false;
    for child in fs::read_dir(&old)? {
        if child?.file_name().to_str().and_then(legacy_name).is_some() {
            has_blob = true;
            break;
        }
    }
    if !has_blob {
        return Ok(()); // Leave a folder with only unrelated files in place.
    }
    let mut backup = dir.with_extension("legacy");
    let mut suffix = 0_u64;
    loop {
        match fs::symlink_metadata(&backup) {
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(e),
            Ok(_) => {
                suffix += 1;
                backup = dir.with_extension(format!("legacy.{suffix}"));
            }
        }
    }
    fs::rename(&old, &backup)?;
    Ok(())
}

/// Deletes a container: renamed away (one step), then removed.
fn delete(root: &Path, name: &str) -> HRESULT {
    let _saves = saves_lock();
    let dir = container_dir(root, name);
    let committed = match current_named(&dir, name) {
        Ok(version) => version.is_some(),
        Err(e) => return io_error!("load_delete_base", e),
    };
    // A legacy-only slot may have failed to migrate at provider open.
    if let Err(e) = quarantine_legacy(root, name, &dir) {
        return io_error!("quarantine_legacy", e);
    }
    if !committed {
        return S_OK;
    }
    let gone = dir.with_extension("gone");
    let _ = std::fs::remove_dir_all(&gone);
    step();
    if let Err(e) = std::fs::rename(&dir, &gone) {
        return io_error!("delete_container", e);
    }
    step();
    let _ = std::fs::remove_dir_all(&gone);
    S_OK
}

/// Reads the named blobs (all of them for `None`) of a container.
fn read(c: &Container, names: Option<Vec<String>>) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let _saves = saves_lock();
    let version = current_named(&c.dir, &c.name)
        .map_err(|e| io_error!("load_read_base", e))?
        .ok_or(BLOB_NOT_FOUND)?;
    let names = names.unwrap_or_else(|| version.blobs.clone());
    names
        .into_iter()
        .map(|name| {
            let i = version
                .blobs
                .iter()
                .position(|b| *b == name)
                .ok_or(BLOB_NOT_FOUND)?;
            let data = std::fs::read(version.blob(i)).map_err(|e| io_error!("read_blob", e))?;
            Ok((name, data))
        })
        .collect()
}

/// One blob as the public API lays it out: name, size, data.
const BLOB: usize = 24;

/// Blobs laid out as the title reads them: the blob array, then each name
/// (NUL-terminated) and its data, with pointers `base` plus offset.
fn layout_blobs(blobs: &[(String, Vec<u8>)], base: usize) -> Vec<u8> {
    let mut out = vec![0u8; blobs.len() * BLOB];
    for (i, (name, data)) in blobs.iter().enumerate() {
        let name_at = base + out.len();
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        let data_at = base + out.len();
        out.extend_from_slice(data);
        let entry = &mut out[i * BLOB..(i + 1) * BLOB];
        entry[..8].copy_from_slice(&name_at.to_le_bytes());
        entry[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        entry[16..].copy_from_slice(&data_at.to_le_bytes());
    }
    out
}

/// The names a title passes (`count` strings, or all blobs if null).
fn names(names: *const *const c_char, count: u32) -> Option<Vec<String>> {
    if names.is_null() {
        return None;
    }
    // SAFETY: the title passes `count` strings.
    let names = unsafe { std::slice::from_raw_parts(names, count as usize) };
    Some(names.iter().map(|&n| text(n).unwrap_or_default()).collect())
}

type This = *const Object;
type ContainerCallback = extern "system" fn(*const ContainerInfo, *mut c_void) -> bool;
type BlobCallback = extern "system" fn(*const BlobInfo, *mut c_void) -> bool;

#[repr(C)]
pub struct ContainerInfo {
    pub name: *const c_char,
    pub display_name: *const c_char,
    pub blob_count: u32,
    pub total_size: u64,
    pub last_modified: i64,
    pub needs_sync: bool,
}

#[repr(C)]
pub struct BlobInfo {
    pub name: *const c_char,
    pub size: u32,
}

/// Calls `callback` with the information of each container that passes
/// `keep` until it returns false; never under our lock (it may call us).
fn report(
    root: &Path,
    keep: impl Fn(&str) -> bool,
    context: *mut c_void,
    callback: ContainerCallback,
) {
    let infos: Vec<(CString, CString, u32, u64, i64)> = {
        let _saves = saves_lock();
        summaries(root)
            .into_iter()
            .filter(|v| keep(&v.name))
            .map(|v| {
                let modified = std::fs::metadata(v.dir.join(MANIFEST))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                (
                    cstring(&v.name),
                    cstring(&v.display),
                    v.count,
                    v.bytes,
                    modified,
                )
            })
            .collect()
    };
    for (name, display, blob_count, total_size, last_modified) in &infos {
        let info = ContainerInfo {
            name: name.as_ptr(),
            display_name: display.as_ptr(),
            blob_count: *blob_count,
            total_size: *total_size,
            last_modified: *last_modified,
            needs_sync: false,
        };
        if !callback(&info, context) {
            break;
        }
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

static INIT: u8 = 0;
static QUOTA_CALL: u8 = 0;
static DELETE: u8 = 0;
static READ: u8 = 0;
static SUBMIT: u8 = 0;

extern "system" fn initialize_async(
    _: This,
    _user: *const c_void,
    config: *const c_char,
    _sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let saves = runtime::title().saves();
    let result = if saves.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        save_warning!("open_provider", "missing_save_root", NO_ACCESS);
        Err(NO_ACCESS)
    } else {
        Provider::open(&saves, text(config).as_deref()).map(|p| xasync::bytes(give(p)))
    };
    xasync::finished_with(block, (&raw const INIT).cast(), result)
}
extern "system" fn initialize_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *mut Provider,
) -> HRESULT {
    xasync::result(block, (&raw const INIT).cast(), out)
}
extern "system" fn close_provider(_: This, provider: *mut Provider) {
    take(provider);
}

extern "system" fn quota_async(
    _: This,
    provider: *const Provider,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = get(provider)
        .ok_or(E_INVALIDARG)
        .map(|p| xasync::bytes(p.remaining() as i64));
    xasync::finished_with(block, (&raw const QUOTA_CALL).cast(), result)
}
extern "system" fn quota_result(_: This, block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    xasync::result(block, (&raw const QUOTA_CALL).cast(), out)
}

extern "system" fn delete_async(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    let hr = match (get(provider), text(name)) {
        (Some(p), Some(name)) if valid_container(&name) => delete(&p.root, &name),
        (Some(_), Some(_)) => INVALID_CONTAINER_NAME,
        _ => E_INVALIDARG,
    };
    xasync::finished(block, (&raw const DELETE).cast(), hr)
}
extern "system" fn delete_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const DELETE).cast(), 0, none, none.cast())
}

/// Reports the container if it exists; a missing one is no error, the
/// callback just does not run.
extern "system" fn container_info(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(name), Some(callback)) = (get(provider), text(name), callback) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    report(&p.root, |n| n == name, context, callback);
    S_OK
}

extern "system" fn enumerate_containers(
    _: This,
    provider: *const Provider,
    context: *mut c_void,
    callback: Option<ContainerCallback>,
) -> HRESULT {
    let (Some(p), Some(callback)) = (get(provider), callback) else {
        return E_INVALIDARG;
    };
    report(&p.root, |_| true, context, callback);
    S_OK
}

/// The container exists once an update to it is submitted.
extern "system" fn create_container(
    _: This,
    provider: *const Provider,
    name: *const c_char,
    out: *mut *mut Container,
) -> HRESULT {
    let (Some(p), Some(name)) = (get(provider), text(name)) else {
        return E_INVALIDARG;
    };
    if !valid_container(&name) {
        return INVALID_CONTAINER_NAME;
    }
    put(out, give(p.container(&name)))
}
extern "system" fn close_container(_: This, container: *mut Container) {
    take(container);
}

extern "system" fn enumerate_blobs(
    _: This,
    container: *const Container,
    prefix: *const c_char,
    context: *mut c_void,
    callback: Option<BlobCallback>,
) -> HRESULT {
    let (Some(c), Some(callback)) = (get(container), callback) else {
        return E_INVALIDARG;
    };
    let prefix = text(prefix).unwrap_or_default();
    let blobs = {
        let _saves = saves_lock();
        match current_named(&c.dir, &c.name) {
            Ok(Some(v)) => v.blobs.into_iter().zip(v.blob_sizes).collect(),
            Ok(None) => Vec::new(),
            Err(e) => {
                save_warning!("enumerate_blobs", e.kind());
                Vec::new()
            }
        }
    };
    for (name, size) in blobs.into_iter().filter(|(n, _)| n.starts_with(&prefix)) {
        let name = cstring(&name);
        let info = BlobInfo {
            name: name.as_ptr(),
            size: size as u32,
        };
        if !callback(&info, context) {
            break;
        }
    }
    S_OK
}

extern "system" fn read_blobs(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: *mut u32,
    size: usize,
    out: *mut u8,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    // SAFETY: the title passes its count.
    let wanted = unsafe { count.as_ref() }.copied().unwrap_or(0);
    let blobs = match read(c, names(blob_names, wanted)) {
        Ok(blobs) => blobs,
        Err(hr) => return hr,
    };
    let bytes = layout_blobs(&blobs, out as usize);
    if out.is_null() || size < bytes.len() {
        return BUFFER_TOO_SMALL;
    }
    // SAFETY: the buffer holds `size` bytes, checked above.
    unsafe { out.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    put(count, blobs.len() as u32)
}

/// Read at once; the result holds the layout with pointers relative to the
/// title's buffer, fixed up when the title takes it.
extern "system" fn read_async(
    _: This,
    container: *const Container,
    blob_names: *const *const c_char,
    count: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = match get(container) {
        Some(c) => read(c, names(blob_names, count)).map(|blobs| layout_blobs(&blobs, 0)),
        None => Err(E_INVALIDARG),
    };
    xasync::finished_with(block, (&raw const READ).cast(), result)
}
extern "system" fn read_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    out: *mut u8,
    count: *mut u32,
) -> HRESULT {
    let mut used = 0;
    let hr = xasync::XAsyncGetResult(block, (&raw const READ).cast(), size, out.cast(), &mut used);
    // The documented error for a small buffer; the result stays for a
    // retry with a larger one.
    if hr == xasync::E_NOT_SUFFICIENT_BUFFER {
        return BUFFER_TOO_SMALL;
    }
    if hr < 0 {
        return hr;
    }
    // The first name follows the blob array, so its offset gives the count.
    let blobs = if used == 0 {
        0
    } else {
        // SAFETY: the result holds at least one blob entry.
        unsafe { out.cast::<usize>().read_unaligned() / BLOB }
    };
    for i in 0..blobs {
        for field in [0, 16] {
            // SAFETY: within the blob array just written.
            unsafe {
                let p = out.add(i * BLOB + field).cast::<usize>();
                p.write_unaligned(p.read_unaligned() + out as usize);
            }
        }
    }
    put(count, blobs as u32)
}

extern "system" fn create_update(
    _: This,
    container: *const Container,
    display: *const c_char,
    out: *mut *mut Arc<Update>,
) -> HRESULT {
    let Some(c) = get(container) else {
        return E_INVALIDARG;
    };
    put(
        out,
        give(Arc::new(Update {
            name: c.name.clone(),
            dir: c.dir.clone(),
            display: text(display),
            changes: Vec::new(),
        })),
    )
}
extern "system" fn close_update(_: This, update: *mut Arc<Update>) {
    take(update);
}

extern "system" fn write_blob(
    _: This,
    update: *mut Arc<Update>,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    // SAFETY: a handle we gave out; the title does not use it concurrently.
    let (Some(update), Some(name)) = (unsafe { update.as_mut() }, text(name)) else {
        return E_INVALIDARG;
    };
    if name.is_empty() || (data.is_null() && size > 0) {
        return E_INVALIDARG;
    }
    if size > MAX_UPDATE {
        save_warning!("write_blob", "update_too_big", UPDATE_TOO_BIG);
        return UPDATE_TOO_BIG;
    }
    let data = if size == 0 {
        Vec::new()
    } else {
        // SAFETY: the title passes `size` bytes.
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    Arc::make_mut(update).changes.push((name, Some(data)));
    S_OK
}

extern "system" fn delete_blob(
    _: This,
    update: *mut Arc<Update>,
    name: *const c_char,
) -> HRESULT {
    // SAFETY: as in `write_blob`.
    match (unsafe { update.as_mut() }, text(name)) {
        (Some(update), Some(name)) if !name.is_empty() => {
            Arc::make_mut(update).changes.push((name, None));
            S_OK
        }
        _ => E_INVALIDARG,
    }
}

extern "system" fn submit_async(
    _: This,
    update: *const Arc<Update>,
    block: *mut AsyncBlock,
) -> HRESULT {
    let identity = (&raw const SUBMIT).cast();
    let Some(snapshot) = get(update).cloned() else {
        return xasync::finished(block, identity, E_INVALIDARG);
    };
    // Cancellation ends the wait, not the accepted commit. A callback
    // entering the FIFO must already be behind this snapshot.
    SAVES.schedule(
        || xasync::pending_status(block, identity),
        move |turn| snapshot.apply(turn),
    )
}
extern "system" fn submit_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const SUBMIT).cast(), 0, none, none.cast())
}

static VTABLE: Methods<30> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),         // 0x18 initialize (blocking)
    initialize_async as *const (),     // 0x20
    initialize_result as *const (),    // 0x28
    close_provider as *const (),       // 0x30
    missing::<7> as *const (),         // 0x38 remaining quota (blocking)
    quota_async as *const (),          // 0x40
    quota_result as *const (),         // 0x48
    missing::<10> as *const (),        // 0x50 delete (blocking)
    delete_async as *const (),         // 0x58
    delete_result as *const (),        // 0x60
    container_info as *const (),       // 0x68
    enumerate_containers as *const (), // 0x70
    missing::<15> as *const (),        // 0x78 by name prefix
    create_container as *const (),     // 0x80
    close_container as *const (),      // 0x88
    missing::<18> as *const (),        // 0x90 all blob info
    enumerate_blobs as *const (),      // 0x98 by name prefix
    read_blobs as *const (),           // 0xa0
    read_async as *const (),           // 0xa8
    read_result as *const (),          // 0xb0
    create_update as *const (),        // 0xb8
    close_update as *const (),         // 0xc0
    write_blob as *const (),           // 0xc8
    delete_blob as *const (),          // 0xd0
    missing::<27> as *const (),        // 0xd8 submit (blocking)
    submit_async as *const (),         // 0xe0
    submit_result as *const (),        // 0xe8
]);

#[cfg(test)]
mod legacy_tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    fn containers(root: &Path) -> Vec<(String, PathBuf)> {
        summaries(root)
            .into_iter()
            .map(|v| (v.name, v.dir.parent().unwrap().to_owned()))
            .collect()
    }

    #[test]
    fn quota_uses_only_complete_versions_and_refreshes_between_operations() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let first = container_dir(root, "first");
        let second = container_dir(root, "second");
        commit(
            &first,
            1,
            "first",
            "",
            &[("one", Source::Data(b"123")), ("two", Source::Data(b"45"))],
        )
        .unwrap();
        commit(&second, 1, "second", "", &[("three", Source::Data(b"abc"))]).unwrap();
        fs::create_dir(first.join("v2")).unwrap();
        fs::write(first.join("v2/manifest"), manifest("first", "", &["torn"])).unwrap();
        assert_eq!(used_bytes(root), 8);
        let update = Update {
            dir: first.clone(),
            name: "first".into(),
            display: None,
            changes: vec![("one".into(), Some(b"6".to_vec()))],
        };
        let old = current(&first).unwrap().unwrap();
        let credit = old.replaced_bytes(&update.changes);
        assert_eq!(credit, 3);
        assert_eq!(no_room(3, credit, QUOTA, 3), None);
        assert_eq!(update.submit(), S_OK);
        assert_eq!(used_bytes(root), 6);
        let reported: Vec<_> = summaries(root)
            .into_iter()
            .map(|v| (v.name, v.count, v.bytes))
            .collect();
        assert_eq!(
            reported,
            [("first".to_owned(), 2, 3), ("second".to_owned(), 1, 3)]
        );
        assert_eq!(current(&first).unwrap().unwrap().blob_sizes, [1, 2]);
        fs::write(second.join("v1/0"), b"abcd").unwrap();
        assert_eq!(used_bytes(root), 7);
    }

    pub(super) struct Fixture(pub(super) PathBuf);

    impl Fixture {
        pub(super) fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("victory-legacy-{}-{unique}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Capture the actual fields on this test thread without installing a global logger.
    #[derive(Clone, Default)]
    struct Warnings(std::sync::Arc<Mutex<Vec<String>>>);

    impl tracing::Subscriber for Warnings {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut line = event.metadata().level().to_string();
            event.record(&mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                line.push_str(&format!(" {}={value:?}", field.name()));
            });
            self.0.lock().unwrap().push(line);
        }
    }

    #[test]
    fn discovery_warns_only_when_no_committed_version_is_readable() {
        extern "system" fn count(_: *const BlobInfo, context: *mut c_void) -> bool {
            // SAFETY: enumerate passes a live, exclusive counter for this call.
            unsafe { *context.cast::<usize>() += 1 };
            true
        }
        let fixture = Fixture::new();
        let root = &fixture.0;
        let name = "private_slot";
        let dir = container_dir(root, name);
        let c = Container {
            dir: dir.clone(),
            name: name.into(),
        };
        let enumerate = || {
            let mut calls = 0_usize;
            let null = std::ptr::null();
            let context = (&raw mut calls).cast();
            assert_eq!(
                enumerate_blobs(null, &c, null.cast(), context, Some(count)),
                S_OK
            );
            calls
        };
        let log = Warnings::default();
        let _guard = tracing::subscriber::set_default(log.clone());
        assert_eq!(enumerate(), 0);
        fs::create_dir(&dir).unwrap();
        assert!(containers(root).is_empty());
        assert_eq!(enumerate(), 0);
        commit(&dir, 1, name, "private_display", &[]).unwrap();
        assert_eq!(enumerate(), 0);
        commit(&dir, 2, name, "", &[("private_blob", Source::Data(b"kept"))]).unwrap();
        fs::create_dir(dir.join("v3")).unwrap();
        assert_eq!(containers(root).len(), 1);
        assert_eq!(enumerate(), 1);
        assert!(log.0.lock().unwrap().is_empty());

        fs::remove_file(dir.join("v2/0")).unwrap();
        for _ in 0..3 {
            assert!(containers(root).is_empty());
            assert_eq!(enumerate(), 0);
        }
        assert!(dir.join("v2/manifest").exists());
        let lines = log.0.lock().unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        for (line, op) in lines.iter().zip(["discover_container", "enumerate_blobs"]) {
            assert!(line.starts_with("WARN") && line.contains(op) && line.contains("category="));
            assert!(!line.contains("private") && !line.contains("victory-legacy-"));
            assert!(!line.contains("no complete committed") && !line.contains("hresult"));
        }
    }

    #[test]
    fn provider_and_update_failures_keep_their_codes_and_hide_private_data() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let blocked = root.join("private.file");
        fs::write(&blocked, b"keep").unwrap();
        let log = Warnings::default();
        let _guard = tracing::subscriber::set_default(log.clone());
        assert!(matches!(
            Provider::open(&blocked, Some("private_config")),
            Err(NO_ACCESS)
        ));
        assert_eq!(fs::read(blocked).unwrap(), b"keep");
        assert_eq!(no_room(1, 1, QUOTA, 1), None);
        assert_eq!(no_room(1, 0, QUOTA, 0), Some(QUOTA_EXCEEDED));
        assert_eq!(no_room(1, 1, QUOTA, 0), Some(OUT_OF_LOCAL_STORAGE));

        let mut update = Arc::new(Update {
            name: "private_slot".into(),
            dir: container_dir(root, "private_slot"),
            display: None,
            changes: Vec::new(),
        });
        let mut bytes = vec![0; MAX_UPDATE + 1];
        let hr = write_blob(
            std::ptr::null(),
            &mut update,
            c"private_blob".as_ptr(),
            bytes.as_ptr(),
            bytes.len(),
        );
        assert_eq!(hr, UPDATE_TOO_BIG);
        let update = Arc::make_mut(&mut update);
        assert!(update.changes.is_empty());
        bytes.pop();
        update.changes.push(("private_blob".into(), Some(bytes)));
        update.changes.push(("extra".into(), Some(vec![0])));
        assert_eq!(update.submit(), UPDATE_TOO_BIG);
        assert!(!update.dir.exists());

        let lines = log.0.lock().unwrap();
        assert_eq!(lines.len(), 5, "{lines:?}");
        for (line, (label, hr)) in lines.iter().zip([
            ("create_provider", NO_ACCESS),
            ("quota_exceeded", QUOTA_EXCEEDED),
            ("insufficient_disk_space", OUT_OF_LOCAL_STORAGE),
            ("write_blob", UPDATE_TOO_BIG),
            ("submit_update", UPDATE_TOO_BIG),
        ]) {
            assert!(
                line.starts_with("WARN")
                    && line.contains("operation=")
                    && line.contains("category=")
            );
            assert!(
                line.contains(label) && line.contains(&format!("hresult=0x{:08X}", hr as u32))
            );
            assert!(!line.contains("private") && !line.contains("victory-legacy-"));
        }
    }

    #[test]
    fn migration_waits_for_every_blob_and_preserves_unrelated_files() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let old = root.join("SARC0001");
        let dir = container_dir(root, "SARC0001");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("save"), b"story").unwrap();
        fs::write(old.join("save.bak"), b"personal backup").unwrap();
        fs::write(old.join("my notes"), b"personal notes").unwrap();
        fs::create_dir(root.join("notes.gone")).unwrap();
        fs::write(old.join(".display"), b"Slot 1").unwrap();
        fs::create_dir(old.join("checkpoint")).unwrap();
        fs::write(old.join("checkpoint/inside"), b"more").unwrap();
        assert!(containers(root).is_empty());
        let update = Update {
            dir: dir.clone(),
            name: "SARC0001".into(),
            display: None,
            changes: vec![("note".into(), Some(b"new".to_vec()))],
        };
        assert_eq!(update.submit(), NO_ACCESS);
        assert!(!dir.exists());
        assert_eq!(fs::read(old.join("save")).unwrap(), b"story");
        assert_eq!(fs::read(old.join("checkpoint/inside")).unwrap(), b"more");

        fs::rename(old.join("checkpoint"), old.join("kept.folder")).unwrap();
        fs::write(old.join("checkpoint"), b"more").unwrap();
        for _ in 0..2 {
            assert_eq!(containers(root), [("SARC0001".to_string(), dir.clone())]);
        }
        let c = Container {
            name: "SARC0001".into(),
            dir,
        };
        assert_eq!(
            read(&c, None).unwrap(),
            [
                ("checkpoint".to_string(), b"more".to_vec()),
                ("save".to_string(), b"story".to_vec()),
            ]
        );
        assert_eq!(current(&c.dir).unwrap().unwrap().display, "Slot 1");
        assert!(!old.join("save").exists());
        assert_eq!(delete(root, "SARC0001"), S_OK);
        assert!(containers(root).is_empty());
        assert_eq!(fs::read(old.join("save.bak")).unwrap(), b"personal backup");
        assert_eq!(fs::read(old.join("my notes")).unwrap(), b"personal notes");
        assert!(root.join("notes.gone").is_dir());
        assert_eq!(fs::read(old.join("kept.folder/inside")).unwrap(), b"more");
    }

    #[test]
    fn coexistence_and_invalid_display_do_not_erase_legacy_data() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let old = root.join("slot");
        let dir = container_dir(root, "slot");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("save"), b"legacy").unwrap();
        fs::write(old.join(".display"), b"\xff\xfe").unwrap();
        assert!(containers(root).is_empty());
        assert!(!dir.exists());
        fs::write(old.join(".display"), "Slot").unwrap();
        commit(&dir, 1, "slot", "", &[("save", Source::Data(b"current"))]).unwrap();
        assert_eq!(containers(root), [("slot".to_owned(), dir.clone())]);
        assert_eq!(fs::read(old.join("save")).unwrap(), b"legacy");
        assert_eq!(fs::read(dir.join("v1/0")).unwrap(), b"current");
        assert_eq!(delete(root, "slot"), S_OK);
        for _ in 0..2 {
            assert!(containers(root).is_empty());
        }
        let backup = dir.with_extension("legacy");
        assert_eq!(fs::read(backup.join("save")).unwrap(), b"legacy");
        assert_eq!(fs::read(backup.join(".display")).unwrap(), b"Slot");
        assert!(!old.exists());
    }

    #[test]
    fn deleting_a_slot_with_partial_cleanup_keeps_prior_backups_and_starts_fresh() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let dir = container_dir(root, "slot");
        let old = root.join("slot");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("checkpoint"), b"leftover").unwrap();
        fs::write(old.join("save.bak"), b"personal backup").unwrap();
        let backup = dir.with_extension("legacy");
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("save"), b"previous backup").unwrap();
        commit(
            &dir,
            1,
            "slot",
            "",
            &[
                ("checkpoint", Source::Data(b"leftover")),
                ("save", Source::Data(b"complete")),
            ],
        )
        .unwrap();
        assert_eq!(delete(root, "slot"), S_OK);
        assert!(containers(root).is_empty());
        assert_eq!(fs::read(backup.join("save")).unwrap(), b"previous backup");
        let retained = dir.with_extension("legacy.1");
        assert_eq!(fs::read(retained.join("checkpoint")).unwrap(), b"leftover");
        assert_eq!(
            fs::read(retained.join("save.bak")).unwrap(),
            b"personal backup"
        );

        // A subsequent update also probes the old name without enumeration.
        let update = Update {
            dir: dir.clone(),
            name: "slot".into(),
            display: None,
            changes: vec![("save".into(), Some(b"new".to_vec()))],
        };
        assert_eq!(update.submit(), S_OK);
        assert_eq!(
            read(
                &Container {
                    name: "slot".into(),
                    dir
                },
                None
            )
            .unwrap(),
            [("save".to_string(), b"new".to_vec())]
        );
        assert_eq!(delete(root, "slot"), S_OK);
        assert!(containers(root).is_empty());
        assert_eq!(fs::read(retained.join("checkpoint")).unwrap(), b"leftover");
    }

    #[test]
    fn deleting_an_unmigrated_slot_keeps_it_out_of_later_enumerations() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let old = root.join("slot");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("save"), b"recoverable").unwrap();
        fs::write(old.join(".display"), b"\xff\xfe").unwrap();
        assert!(containers(root).is_empty());
        let dir = container_dir(root, "slot");
        assert!(!dir.exists());
        assert_eq!(delete(root, "slot"), S_OK);
        let backup = dir.with_extension("legacy");
        assert_eq!(fs::read(backup.join("save")).unwrap(), b"recoverable");
        fs::write(backup.join(".display"), "Readable again").unwrap();
        assert!(containers(root).is_empty());
        assert_eq!(delete(root, "slot"), S_OK);
        assert!(!old.exists());
        let missing = root.join("missing");
        assert_eq!(delete(&missing, "slot"), S_OK);
        assert!(!missing.exists());
    }

    #[test]
    fn new_slots_never_probe_overlong_or_case_folded_legacy_paths() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let old = root.join("Slot");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("save"), b"other case").unwrap();
        // Keep provider-wide quota accounting from migrating this slot.
        fs::write(old.join(".display"), b"\xff\xfe").unwrap();
        let long = format!("{}x", "a.".repeat(127));
        assert!(valid_container(&long) && file_name(&long).len() > 255);
        for name in ["slot", long.as_str()] {
            assert!(legacy_dir(root, name).unwrap().is_none());
            let dir = container_dir(root, name);
            let update = Update {
                dir: dir.clone(),
                name: name.into(),
                display: None,
                changes: vec![("new".into(), Some(b"fresh".to_vec()))],
            };
            assert_eq!(update.submit(), S_OK);
            assert_eq!(
                read(
                    &Container {
                        name: name.into(),
                        dir
                    },
                    None
                )
                .unwrap(),
                [("new".to_string(), b"fresh".to_vec())]
            );
            assert_eq!(delete(root, name), S_OK);
            assert_eq!(fs::read(old.join("save")).unwrap(), b"other case");
        }
        assert_eq!(legacy_dir(root, "Slot").unwrap(), Some(old));
    }

    #[test]
    fn a_conflicting_legacy_path_does_not_count_as_a_missing_save() {
        let fixture = Fixture::new();
        let old = fixture.0.join("slot");
        fs::write(&old, b"personal file").unwrap();
        let dir = container_dir(&fixture.0, "slot");
        let update = Update {
            dir: dir.clone(),
            name: "slot".into(),
            display: None,
            changes: vec![("save".into(), Some(b"new".to_vec()))],
        };
        assert_eq!(update.submit(), NO_ACCESS);
        assert!(!dir.exists());
        assert_eq!(delete(&fixture.0, "slot"), NO_ACCESS);
        assert_eq!(fs::read(old).unwrap(), b"personal file");
    }

    #[cfg(windows)]
    #[test]
    fn a_failed_quarantine_leaves_the_current_version_live() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let root = &fixture.0;
        let old = root.join("slot");
        let dir = container_dir(root, "slot");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("save"), b"old").unwrap();
        commit(&dir, 1, "slot", "", &[("save", Source::Data(b"active"))]).unwrap();
        // Open a directory without FILE_SHARE_DELETE to exercise a real rename failure.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000)
            .open(&old)
            .unwrap();
        assert_eq!(delete(root, "slot"), NO_ACCESS);
        assert_eq!(fs::read(dir.join("v1/0")).unwrap(), b"active");
        assert_eq!(fs::read(old.join("save")).unwrap(), b"old");
        drop(lock);
        assert_eq!(delete(root, "slot"), S_OK);
        assert!(containers(root).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_blob_is_retryable_without_shadowing_the_old_save() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let old = fixture.0.join("slot");
        fs::create_dir(&old).unwrap();
        let save = old.join("save");
        fs::write(&save, b"locked").unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&save)
            .unwrap();
        assert!(containers(&fixture.0).is_empty());
        assert!(!container_dir(&fixture.0, "slot").exists());
        drop(lock);
        assert_eq!(fs::read(&save).unwrap(), b"locked");
        let dir = container_dir(&fixture.0, "slot");
        let update = Update {
            dir: dir.clone(),
            name: "slot".into(),
            display: None,
            changes: vec![("note".into(), Some(b"new".to_vec()))],
        };
        assert_eq!(update.submit(), S_OK);
        assert_eq!(
            read(
                &Container {
                    name: "slot".into(),
                    dir
                },
                None
            )
            .unwrap(),
            [
                ("note".to_string(), b"new".to_vec()),
                ("save".to_string(), b"locked".to_vec())
            ]
        );
        assert!(!old.exists());
    }

    #[test]
    fn copied_blob_survives_removal_of_its_source() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::write(&source, b"kept").unwrap();
        copy_flushed(&source, &target).unwrap();
        fs::remove_file(&source).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"kept");
        assert!(copy_flushed(&source, &target).is_err());
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::modules::xgameruntime::method;

    fn block() -> AsyncBlock {
        AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        }
    }

    static STEPS: AtomicU32 = AtomicU32::new(0);

    /// In a child process of the crash test, stops for good at the step
    /// `VICTORY_SAVE_STOP` names and says so.
    pub(super) fn crash_point() {
        let Ok(stop) = std::env::var("VICTORY_SAVE_STOP") else {
            return;
        };
        if stop.parse() == Ok(STEPS.fetch_add(1, Ordering::SeqCst) + 1) {
            println!("STOPPED");
            let _ = std::io::stdout().flush();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    }

    /// The per-user quota and the host disk fail with their own errors.
    #[test]
    fn a_full_disk_is_not_the_quota() {
        let mb = 1 << 20;
        assert_eq!(no_room_check(2 * mb, 0, 0, mb), Some(OUT_OF_LOCAL_STORAGE));
        assert_eq!(
            no_room_check(2 * mb, 0, QUOTA - mb, 100 * mb),
            Some(QUOTA_EXCEEDED)
        );
        // Replacing a blob of the same size fits a full quota.
        assert_eq!(no_room_check(mb, mb, QUOTA, 100 * mb), None);
        assert_eq!(no_room_check(mb, 0, 0, mb), None);
    }

    fn update(root: &Path, display: &str, changes: &[(&str, Option<&str>)]) -> HRESULT {
        Update {
            name: "Slot".into(),
            dir: container_dir(root, "Slot"),
            display: Some(display.into()),
            changes: changes
                .iter()
                .map(|(n, d)| (n.to_string(), d.map(|d| d.as_bytes().to_vec())))
                .collect(),
        }
        .submit()
    }

    /// The container `Slot`: display name and blobs.
    fn state(root: &Path) -> Option<(String, Vec<(String, String)>)> {
        let c = Provider { root: root.into() }.container("Slot");
        let display = current_named(&c.dir, "Slot").unwrap()?.display;
        let blobs = read(&c, None).unwrap();
        let text = |(n, d): (String, Vec<u8>)| (n, String::from_utf8(d).unwrap());
        Some((display, blobs.into_iter().map(text).collect()))
    }

    fn old_state() -> Option<(String, Vec<(String, String)>)> {
        Some((
            "one".into(),
            vec![("a".into(), "old a".into()), ("b".into(), "old b".into())],
        ))
    }

    /// Run by the crash test in a child process; does nothing otherwise.
    #[test]
    fn crash_child() {
        let (Ok(root), Ok(op)) = (
            std::env::var("VICTORY_SAVE_CHILD"),
            std::env::var("VICTORY_SAVE_OP"),
        ) else {
            return;
        };
        let root = PathBuf::from(root);
        let hr = if op == "update" {
            update(
                &root,
                "two",
                &[("a", Some("new a")), ("b", None), ("c", Some("new c"))],
            )
        } else {
            delete(&root, "Slot")
        };
        assert_eq!(hr, S_OK);
        println!("FINISHED");
    }

    /// Kills a process in the middle of an update (and of a deletion) at
    /// every step: what is left is the whole old container or the whole
    /// new one.
    #[test]
    fn a_kill_at_any_step_leaves_old_or_new() {
        let new = Some((
            "two".into(),
            vec![("a".into(), "new a".into()), ("c".into(), "new c".into())],
        ));
        for (op, after) in [("update", new), ("delete", None)] {
            let mut seen = (0, 0);
            for stop in 1.. {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                assert_eq!(
                    update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]),
                    S_OK
                );
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "modules::xgamesave::tests::crash_child",
                        "--nocapture",
                    ])
                    .args(["--test-threads=1"])
                    .env("VICTORY_SAVE_CHILD", root)
                    .env("VICTORY_SAVE_OP", op)
                    .env("VICTORY_SAVE_STOP", stop.to_string())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let out = std::io::BufReader::new(child.stdout.take().unwrap());
                let mut finished = false;
                for line in out.lines() {
                    let line = line.unwrap();
                    if line.contains("STOPPED") {
                        break;
                    }
                    finished |= line.contains("FINISHED");
                }
                let _ = child.kill();
                child.wait().unwrap();
                let left = state(root);
                if left == old_state() {
                    seen.0 += 1;
                } else {
                    assert_eq!(left, after, "{op}, killed at step {stop}");
                    seen.1 += 1;
                }
                if finished {
                    break;
                }
            }
            assert!(seen.0 > 0 && seen.1 > 1, "{op}: {seen:?}");
        }
    }

    /// A kept blob that cannot be hard-linked (NTFS allows 1024 links to a
    /// file) is copied into the new version with its exact bytes.
    #[cfg(windows)]
    #[test]
    fn a_kept_blob_past_the_link_limit_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]),
            S_OK
        );
        const NTFS: &str = "the temp folder must be on NTFS, which allows 1024 links to a file";
        let old_b = container_dir(root, "Slot").join("v1").join("1");
        for i in 0..1023 {
            std::fs::hard_link(&old_b, links.path().join(i.to_string())).expect(NTFS);
        }
        let full = std::fs::hard_link(&old_b, links.path().join("full")).expect_err(NTFS);
        assert_eq!(full.kind(), std::io::ErrorKind::TooManyLinks, "{NTFS}");

        assert_eq!(update(root, "two", &[("a", Some("new a"))]), S_OK);

        let new = (
            "two".into(),
            vec![("a".into(), "new a".into()), ("b".into(), "old b".into())],
        );
        assert_eq!(state(root), Some(new));
        assert!(!old_b.exists());
        assert_eq!(std::fs::read(links.path().join("0")).unwrap(), b"old b");
    }

    #[test]
    fn names_are_exact() {
        for name in ["Save_1", "slot/2", "a.b c%", "\u{e9}t\u{e9}"] {
            let file = file_name(name);
            assert!(!file.contains(['.', '/', ' ']), "{file}");
            assert_eq!(layout::decode(&file).as_deref(), Some(name));
        }
        assert_eq!(layout::decode("x.new"), None);
        for good in ["Profile/Slot_1", "a/b/Save-2.sav", "x", &"a".repeat(256)] {
            assert!(valid_container(good), "{good}");
        }
        for bad in [
            "a b",
            "",
            "a/",
            "a.",
            "a..b",
            "a.b/c",
            "a-b/c",
            &"a".repeat(257),
        ] {
            assert!(!valid_container(bad), "{bad}");
        }

        // Containers and blobs differing only in case, reserved device
        // names, characters the host forbids, long names: all distinct.
        let dir = tempfile::tempdir().unwrap();
        let p = Provider {
            root: dir.path().into(),
        };
        let long = "n".repeat(300);
        let blobs = [
            "A",
            "a",
            "CON",
            "nul.txt",
            "x/y:z*?\"<>|",
            long.as_str(),
            "end. ",
        ];
        for container in ["Save", "save", "SAVE/CON.x"] {
            let c = p.container(container);
            let u = Update {
                name: c.name.clone(),
                dir: c.dir.clone(),
                display: None,
                changes: blobs
                    .iter()
                    .map(|b| (b.to_string(), Some(format!("{container}:{b}").into_bytes())))
                    .collect(),
            };
            assert_eq!(u.submit(), S_OK, "{container}");
        }
        let _saves = saves_lock();
        let names: Vec<String> = summaries(dir.path()).into_iter().map(|c| c.name).collect();
        drop(_saves);
        assert_eq!(names, ["SAVE/CON.x", "Save", "save"]);
        for container in ["Save", "save", "SAVE/CON.x"] {
            let read = read(&p.container(container), None).unwrap();
            let mut expected: Vec<_> = blobs
                .iter()
                .map(|b| (b.to_string(), format!("{container}:{b}").into_bytes()))
                .collect();
            expected.sort();
            assert_eq!(read, expected, "{container}");
        }
    }

    #[test]
    fn the_old_layout_moves_over() {
        let saves = tempfile::tempdir().unwrap();
        let root = saves
            .path()
            .join(format!("{:016X}", xuser::XUID))
            .join("scid");
        let old = root.join("Player");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("Save%20Game%20Data"), b"data").unwrap();
        std::fs::write(old.join("Save%20Game%20Header"), b"header").unwrap();
        std::fs::write(old.join("Save%20Game%20Data.new"), b"half").unwrap();
        std::fs::write(old.join(".display"), b"Chapter 1").unwrap();
        let p = Provider::open(saves.path(), Some("scid")).unwrap();
        assert!(!old.join("Save%20Game%20Data").exists());
        assert!(!old.join("Save%20Game%20Header").exists());
        assert!(!old.join(".display").exists());
        // Unrelated files are safely preserved rather than recursively removed.
        assert!(old.join("Save%20Game%20Data.new").exists());
        let c = p.container("Player");
        let blobs = read(&c, None).unwrap();
        assert_eq!(
            blobs,
            [
                ("Save Game Data".into(), b"data".to_vec()),
                ("Save Game Header".into(), b"header".to_vec())
            ]
        );
        let v = current_named(&c.dir, "Player").unwrap().unwrap();
        assert_eq!(
            (v.dir.file_name(), v.display.as_str()),
            (Some("v1".as_ref()), "Chapter 1")
        );
    }

    /// An empty configuration id names none. As a folder name it would be
    /// the folder every configuration lives in, whose folders then look
    /// like containers of the old layout and are converted away.
    #[test]
    fn an_empty_configuration_id_is_the_default_one() {
        let saves = tempfile::tempdir().unwrap();
        let scid = Provider::open(saves.path(), Some("scid")).unwrap();
        assert_eq!(update(&scid.root, "one", &[("a", Some("kept"))]), S_OK);
        let kept = Some(("one".into(), vec![("a".into(), "kept".into())]));
        assert_eq!(state(&scid.root), kept);

        let empty = Provider::open(saves.path(), Some("")).unwrap();
        assert!(scid.root.is_dir(), "another configuration's saves are gone");
        assert_eq!(state(&scid.root), kept);
        let default = Provider::open(saves.path(), None).unwrap();
        assert_eq!(empty.root, default.root);

        // Named configurations stay apart, from it and from each other.
        assert_ne!(empty.root, scid.root);
        assert_eq!(state(&empty.root), None);
        let other = Provider::open(saves.path(), Some("other")).unwrap();
        assert_eq!(state(&other.root), None);
        assert_eq!(state(&scid.root), kept);
    }

    #[test]
    fn saves_persist_across_providers() {
        let this: This = &OBJECT;
        let saves = tempfile::tempdir().unwrap();
        let provider = give(Provider::open(saves.path(), Some("scid")).unwrap());

        // Write two blobs through an update.
        let mut container = std::ptr::null_mut();
        type Create = extern "system" fn(
            This,
            *const Provider,
            *const c_char,
            *mut *mut Container,
        ) -> HRESULT;
        let create = method::<Create>(&OBJECT, 0x80);
        assert_eq!(
            create(this, provider, c"bad name".as_ptr(), &mut container),
            INVALID_CONTAINER_NAME
        );
        assert_eq!(
            create(this, provider, c"Slot_1".as_ptr(), &mut container),
            S_OK
        );
        let mut update = std::ptr::null_mut();
        type Update_ = extern "system" fn(
            This,
            *const Container,
            *const c_char,
            *mut *mut Arc<Update>,
        ) -> HRESULT;
        assert_eq!(
            method::<Update_>(&OBJECT, 0xb8)(this, container, c"Chapter 1".as_ptr(), &mut update),
            S_OK
        );
        type Write =
            extern "system" fn(This, *mut Arc<Update>, *const c_char, *const u8, usize) -> HRESULT;
        let write = method::<Write>(&OBJECT, 0xc8);
        assert_eq!(
            write(this, update, c"world".as_ptr(), b"hello".as_ptr(), 5),
            S_OK
        );
        assert_eq!(
            write(this, update, c"player.dat".as_ptr(), b"xy".as_ptr(), 2),
            S_OK
        );
        assert_eq!(
            write(this, update, c"gone".as_ptr(), b"z".as_ptr(), 1),
            S_OK
        );
        type Delete = extern "system" fn(This, *mut Arc<Update>, *const c_char) -> HRESULT;
        assert_eq!(
            method::<Delete>(&OBJECT, 0xd0)(this, update, c"gone".as_ptr()),
            S_OK
        );
        type Submit = extern "system" fn(This, *const Arc<Update>, *mut AsyncBlock) -> HRESULT;
        let mut b = block();
        assert_eq!(method::<Submit>(&OBJECT, 0xe0)(this, update, &mut b), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        close_update(this, update);
        close_container(this, container);
        close_provider(this, provider);

        // A new provider sees the container and reads both blobs back.
        let provider = give(Provider::open(saves.path(), Some("scid")).unwrap());
        extern "system" fn seen(info: *const ContainerInfo, context: *mut c_void) -> bool {
            // SAFETY: valid during the callback; the context is the test's vector.
            let (info, out) = unsafe {
                (
                    &*info,
                    &mut *context.cast::<Vec<(String, String, u32, u64)>>(),
                )
            };
            out.push((
                text(info.name).unwrap(),
                text(info.display_name).unwrap(),
                info.blob_count,
                info.total_size,
            ));
            true
        }
        let mut found: Vec<(String, String, u32, u64)> = Vec::new();
        let context = (&raw mut found).cast();
        assert_eq!(
            enumerate_containers(this, provider, context, Some(seen)),
            S_OK
        );
        assert_eq!(found, [("Slot_1".into(), "Chapter 1".into(), 2, 7)]);

        let mut container = std::ptr::null_mut();
        assert_eq!(
            create_container(this, provider, c"Slot_1".as_ptr(), &mut container),
            S_OK
        );
        let mut b = block();
        let wanted = [c"world".as_ptr(), c"player.dat".as_ptr()];
        assert_eq!(
            read_async(this, container, wanted.as_ptr(), 2, &mut b),
            S_OK
        );
        assert_eq!(xasync::XAsyncGetStatus(&mut b, true), S_OK);
        let mut size = 0;
        assert_eq!(xasync::XAsyncGetResultSize(&mut b, &mut size), S_OK);
        assert_eq!(
            size,
            2 * BLOB + "world\0hello".len() + "player.dat\0xy".len()
        );
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let mut count = 0;
        assert_eq!(
            read_result(this, &mut b, 8, buffer.as_mut_ptr().cast(), &mut count),
            BUFFER_TOO_SMALL
        );
        assert_eq!(
            read_result(this, &mut b, size, buffer.as_mut_ptr().cast(), &mut count),
            S_OK
        );
        assert_eq!(count, 2);
        let blob = |i: usize| {
            // SAFETY: the layout the call wrote.
            unsafe {
                let entry = buffer.as_ptr().cast::<u8>().add(i * BLOB);
                let name = text(entry.cast::<*const c_char>().read_unaligned()).unwrap();
                let len = entry.add(8).cast::<u32>().read_unaligned() as usize;
                let data = std::slice::from_raw_parts(
                    entry.add(16).cast::<*const u8>().read_unaligned(),
                    len,
                );
                (name, data.to_vec())
            }
        };
        assert_eq!(blob(0), ("world".into(), b"hello".to_vec()));
        assert_eq!(blob(1), ("player.dat".into(), b"xy".to_vec()));

        let missing = [c"nothing".as_ptr()];
        let mut one = 1;
        let mut small = [0u8; 8];
        let read_now = method::<
            extern "system" fn(
                This,
                *const Container,
                *const *const c_char,
                *mut u32,
                usize,
                *mut u8,
            ) -> HRESULT,
        >(&OBJECT, 0xa0);
        assert_eq!(
            read_now(
                this,
                container,
                missing.as_ptr(),
                &mut one,
                8,
                small.as_mut_ptr()
            ),
            BLOB_NOT_FOUND
        );
        assert_eq!(
            read_now(
                this,
                container,
                wanted.as_ptr(),
                &mut 2,
                8,
                small.as_mut_ptr()
            ),
            BUFFER_TOO_SMALL
        );

        // Quota counts the blobs; deleting the container frees it.
        let mut b = block();
        assert_eq!(quota_async(this, provider, &mut b), S_OK);
        let mut left = 0i64;
        assert_eq!(quota_result(this, &mut b, &mut left), S_OK);
        assert!(left as u64 <= QUOTA - 7);
        let mut b = block();
        assert_eq!(
            delete_async(this, provider, c"Slot_1".as_ptr(), &mut b),
            S_OK
        );
        assert_eq!(delete_result(this, &mut b), S_OK);
        found.clear();
        let context = (&raw mut found).cast();
        assert_eq!(
            enumerate_containers(this, provider, context, Some(seen)),
            S_OK
        );
        assert!(found.is_empty());
        close_container(this, container);
        close_provider(this, provider);
    }

    /// Only `v<N>` as `commit` writes it is a version: `v01` and the like
    /// are neither read, counted nor removed (#870).
    #[test]
    fn a_noncanonical_folder_does_not_remove_a_committed_save() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]),
            S_OK
        );
        let slot = container_dir(root, "Slot");
        for stray in ["v01", "v001", "v+1", "v0", "v02"] {
            std::fs::create_dir(slot.join(stray)).unwrap();
        }
        assert_eq!(state(root), old_state());
        assert!(slot.join("v1").is_dir());
        for stray in ["v01", "v001", "v+1", "v0", "v02"] {
            assert!(slot.join(stray).exists(), "{stray} was removed");
        }
    }

    /// A newer version folder that does not read (an empty folder, a file,
    /// a broken manifest) neither hides the committed save, nor removes it,
    /// nor blocks the next update, which goes above it.
    #[test]
    fn an_unreadable_newer_version_does_not_cost_the_save() {
        type Make = fn(&Path);
        let strays: [(&str, Make); 3] = [
            ("empty folder", |p| std::fs::create_dir(p).unwrap()),
            ("file", |p| std::fs::write(p, b"not a version").unwrap()),
            ("broken manifest", |p| {
                std::fs::create_dir(p).unwrap();
                std::fs::write(p.join(MANIFEST), [9, 0, 0, 0, b'x']).unwrap();
            }),
        ];
        for (what, make) in strays {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            assert_eq!(
                update(root, "one", &[("a", Some("old a")), ("b", Some("old b"))]),
                S_OK
            );
            let slot = container_dir(root, "Slot");
            make(&slot.join("v2"));

            assert_eq!(state(root), old_state(), "{what}: read");
            assert!(slot.join("v1").is_dir(), "{what}: v1 was removed");

            assert_eq!(
                update(root, "two", &[("a", Some("new a"))]),
                S_OK,
                "{what}: update"
            );
            let blobs = vec![("a".into(), "new a".into()), ("b".into(), "old b".into())];
            let after = Some(("two".into(), blobs));
            assert_eq!(state(root), after, "{what}: after the update");
            assert!(
                slot.join("v3").is_dir(),
                "{what}: the update did not go above v2"
            );
            // Read again: the new version stays the container.
            assert_eq!(state(root), after, "{what}: second read");
        }
    }

    /// With no readable version at all, reads and updates fail and nothing
    /// is removed.
    #[test]
    fn no_readable_version_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(update(root, "one", &[("a", Some("old a"))]), S_OK);
        let slot = container_dir(root, "Slot");
        std::fs::write(slot.join("v1").join(MANIFEST), [1, 2, 3]).unwrap();
        let c = Provider { root: root.into() }.container("Slot");
        assert_eq!(read(&c, None).err(), Some(NO_ACCESS));
        assert_eq!(update(root, "two", &[("a", Some("new a"))]), NO_ACCESS);
        assert!(slot.join("v1").join("0").is_file());
        assert!(!slot.join("v2").exists());
    }

    /// Newer versions that are torn, missing blob files, or carry another
    /// container's manifest name never displace or prune the last complete
    /// save, and non-canonical folders (`v09`) / non-canonical `.new` names
    /// are left untouched.
    #[test]
    fn a_bad_newer_version_does_not_displace_the_last_complete_save() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = container_dir(tmp.path(), "test");
        commit(
            &dir,
            1,
            "test",
            "",
            &[("checkpoint", Source::Data(b"last good"))],
        )
        .unwrap();
        std::fs::create_dir(dir.join("v2")).unwrap();
        std::fs::write(dir.join("v2").join(MANIFEST), b"torn").unwrap();
        std::fs::create_dir(dir.join("v3")).unwrap();
        std::fs::write(dir.join("v3").join(MANIFEST), manifest("test", "", &["missing"])).unwrap();
        commit(
            &dir,
            4,
            "another slot",
            "",
            &[("checkpoint", Source::Data(b"wrong slot"))],
        )
        .unwrap();
        std::fs::create_dir(dir.join("v09")).unwrap();
        std::fs::create_dir(dir.join("notes.new")).unwrap();
        std::fs::create_dir(dir.join("v99.new")).unwrap();

        let c = Container {
            dir: dir.clone(),
            name: "test".into(),
        };
        assert_eq!(read(&c, None).unwrap()[0].1, b"last good");
        assert!(dir.join("v1").is_dir());
        assert!(dir.join("notes.new").is_dir());
        assert!(!dir.join("v99.new").exists());

        let update = Update {
            dir: dir.clone(),
            name: "test".into(),
            display: None,
            changes: vec![("checkpoint".into(), Some(b"next".to_vec()))],
        };
        assert_eq!(update.submit(), S_OK);
        assert!(dir.join("v5").join(MANIFEST).is_file());
        assert_eq!(read(&c, None).unwrap()[0].1, b"next");
        assert!(dir.join("v09").is_dir());
        assert!(dir.join("notes.new").is_dir());
    }

    /// A newer version whose manifest lost its tail (#5210 / #528) does not
    /// displace the last complete save. Cut at a string boundary, the manifest
    /// still parses, with fewer blob names (or none) whose files the version
    /// holds, and before the count it was read as the whole save, pruning the
    /// older one.
    #[test]
    fn a_newer_version_with_a_torn_manifest_does_not_displace_the_last_complete_save() {
        let base = tempfile::tempdir().unwrap();
        let full = manifest("slot", "Slot", &["a", "b", "c"]);
        let mut displaced = Vec::new();
        for cut in 0..full.len() {
            let root = base.path().join(cut.to_string());
            let dir = container_dir(&root, "slot");
            let old = [
                ("a", Source::Data(b"old a")),
                ("b", Source::Data(b"old b")),
                ("c", Source::Data(b"old c")),
            ];
            commit(&dir, 1, "slot", "Slot", &old).unwrap();
            let new = [
                ("a", Source::Data(b"new a")),
                ("b", Source::Data(b"new b")),
                ("c", Source::Data(b"new c")),
            ];
            commit(&dir, 2, "slot", "Slot", &new).unwrap();
            std::fs::write(dir.join("v2").join(MANIFEST), &full[..cut]).unwrap();
            let c = Container {
                dir: dir.clone(),
                name: "slot".into(),
            };
            let read = read(&c, None);
            if !dir.join("v1").is_dir()
                || read.as_ref().is_ok_and(|b| b.len() != 3 || b[0].1 != b"old a")
                || read.is_err()
            {
                displaced.push(cut);
            }
        }
        assert_eq!(
            displaced,
            [0_usize; 0],
            "cuts of {} bytes that displaced v1",
            full.len()
        );
    }

    /// The count sits beside the manifest, which keeps its bytes, so a build
    /// without the count still reads the saves this one writes. A version from
    /// before the count (no `blobs` file) and an empty save still load; a count
    /// that does not match, or was itself cut short, is skipped.
    #[test]
    fn the_blob_count_keeps_old_and_empty_saves_readable() {
        assert_eq!(
            manifest("s", "", &["ab"]),
            b"\x01\0\0\0s\0\0\0\0\x02\0\0\0ab"
        );
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path();
        let names = |dir: &Path, name: &str| {
            let c = Container {
                dir: dir.to_owned(),
                name: name.into(),
            };
            read(&c, None)
                .unwrap()
                .into_iter()
                .map(|(n, d)| (n, String::from_utf8(d).unwrap()))
                .collect::<Vec<_>>()
        };

        // Written before the count.
        let dir = container_dir(root, "old");
        commit(&dir, 1, "old", "", &[("a", Source::Data(b"kept"))]).unwrap();
        assert_eq!(
            std::fs::read(dir.join("v1").join(BLOB_COUNT)).unwrap(),
            1_u32.to_le_bytes()
        );
        std::fs::remove_file(dir.join("v1").join(BLOB_COUNT)).unwrap();
        assert_eq!(names(&dir, "old"), [("a".to_owned(), "kept".to_owned())]);

        // An empty save is a whole one.
        let dir = container_dir(root, "empty");
        commit(&dir, 1, "empty", "", &[("a", Source::Data(b"first"))]).unwrap();
        commit(&dir, 2, "empty", "", &[]).unwrap();
        assert!(names(&dir, "empty").is_empty());
        assert!(!dir.join("v1").exists());

        // A count that does not match the manifest, or is cut short.
        for count in [&2_u32.to_le_bytes()[..], &[1, 0][..], &[][..]] {
            let dir = container_dir(&root.join(count.len().to_string()), "bad");
            commit(&dir, 1, "bad", "", &[("a", Source::Data(b"good"))]).unwrap();
            commit(&dir, 2, "bad", "", &[("a", Source::Data(b"newer"))]).unwrap();
            std::fs::write(dir.join("v2").join(BLOB_COUNT), count).unwrap();
            assert_eq!(
                names(&dir, "bad"),
                [("a".to_owned(), "good".to_owned())],
                "count {count:?}"
            );
            assert!(dir.join("v1").is_dir());
        }
    }
}
