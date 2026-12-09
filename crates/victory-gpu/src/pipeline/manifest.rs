//! The warm manifest: for each title pipeline made in an earlier run of the
//! same build, the name of its entry in the host pipeline library
//! (`super::library::name`), so that a start after the first can pass over a
//! pipeline made only for the early/warm list without translating its shaders
//! or describing its host pipeline to learn that name.
//!
//! A library name is a hash of the host description, which follows from the
//! title pipeline's key only for one build of everything between them: the
//! executable (translator, root signatures, the host's description of the
//! state), the translation's settings (`shader_cache::translation`), the
//! driver, the static samplers' places (`super::samplers::order`), the host's
//! D3D12 runtime and the environment's switches. The file holds a hash of all
//! of them ([`Parts`]); a file of another identity is not read, and the next
//! save writes it anew. (This tree has no shader-replacement mechanism, so
//! there is no replacement part; the translator's settings cover the form a
//! translation takes.)
//!
//! The file, `warm-manifest-v1.bin` beside the library's blobs: [`MAGIC`], the
//! identity (32 bytes), then records of 32 bytes: the title pipeline's key and
//! its library name, 16 bytes each (both are 32 hex digits). A torn last record
//! is ignored; of two records of one key the later wins. It is written whole,
//! to a temporary name renamed over it, by whoever saves the list of creations
//! (`super::library::save`), when something changed.
//!
//! `VICTORY_WARM_MANIFEST`: unset, empty, `1`, `on`, `true` or `yes` on; `0`,
//! `off`, `false` or `no` off; `verify` makes each pipeline the manifest would
//! pass over anyway and warns of an entry whose name differs. Any other value
//! warns and is on.
//!
//! Adaptation note: larp keeps one blob file per pipeline, so "on disk" is a
//! per-name file check. Here the persisted form is the single host pipeline
//! library (`host-pipelines.bin`); [`super::library::blob_on_disk`] checks that
//! file, and a passed-over pipeline is loaded by name at its first draw (the
//! library load validates the description, so a stale name self-heals: it is
//! made anew and the entry replaced). Without scoped shader-cache keys (audit
//! B1, out of this plan's scope) the first manifest after a change rebuilds
//! once; that is accepted.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const FILE: &str = "warm-manifest-v1.bin";
const MAGIC: &[u8; 8] = b"VICMAN01";
/// The first of the identity's parts: a change of the format or of what a
/// name follows from changes it.
const VERSION: &[u8] = b"warm-manifest-v1";
const IDENTITY: usize = 32;
const HEADER: usize = MAGIC.len() + IDENTITY;
const RECORD: usize = 32;

/// Variables of these names change nothing a library name follows from:
/// runtime knobs (wait budgets, scheduling, retention, logging, this switch).
/// Adapted from larp's 15 to this tree's flags. CRITICAL: the hot-path A/B
/// families ([`RUNTIME_ONLY_PREFIXES`]) must stay out of the identity, or the
/// manifest resets on every comparison run and the feature is useless.
const RUNTIME_ONLY: [&str; 36] = [
    "VICTORY_PRELOAD",
    "VICTORY_KEEP_DRAWN_PIPELINES",
    "VICTORY_QUAD_PREWARM",
    "VICTORY_QUAD_VARIANT_WAIT",
    "VICTORY_PIPELINE_WAIT_MS",
    "VICTORY_PIPELINE_HOLD_PRIORITY",
    "VICTORY_PIPELINE_WORKERS",
    "VICTORY_PIPELINE_LOWEST",
    "VICTORY_PIPELINE_SLOW",
    "VICTORY_PIPELINE_WAIT_ALL",
    "VICTORY_PIPELINE_WAIT_SHARED",
    "VICTORY_PIPELINE_COMPUTE_WAIT",
    "VICTORY_PIPELINE_BOOK",
    "VICTORY_PIPELINE_JOURNAL",
    "VICTORY_SCREEN_WAIT_MS",
    "VICTORY_COMPUTE_WAIT_MS",
    "VICTORY_HELD_FRAME_MS",
    "VICTORY_FIRST_HOLD",
    "VICTORY_EARLY_LIST",
    "VICTORY_EARLY_ALL",
    "VICTORY_EARLY_KEEP_RUNS",
    "VICTORY_LIBRARY_KEEP_MB",
    "VICTORY_LIBRARY_SAVE_S",
    "VICTORY_LIBRARY_SAVE_BUSY_S",
    "VICTORY_LIBRARY_TRIM",
    "VICTORY_LIBRARY_LOCK",
    "VICTORY_LIBRARY_MAP",
    "VICTORY_LIBRARY_HANDLE",
    "VICTORY_LIBRARY_STORE_LATER",
    "VICTORY_LIBRARY_REBUILD",
    "VICTORY_WARM_BAD_SKIP",
    "VICTORY_DROP_DXIL",
    "VICTORY_LOG",
    "VICTORY_GPU_TIMING",
    "VICTORY_TRACY_FINE",
    "VICTORY_WARM_MANIFEST",
];

/// Nor do those with these prefixes: the runtime hot-path families a run A/Bs
/// (command recording, memory, scheduling), never a pipeline's description.
/// The completeness test ([`tests`]) proves none of them names a translator
/// switch or another description input.
const RUNTIME_ONLY_PREFIXES: [&str; 26] = [
    "VICTORY_PRELOAD_",
    "VICTORY_LOG_",
    "VICTORY_NARROW_",
    "VICTORY_THIN",
    "VICTORY_ASK_",
    "VICTORY_GUARD_",
    "VICTORY_LAND_",
    "VICTORY_TEXTURE_",
    "VICTORY_TEXTURES_",
    "VICTORY_CARD_",
    "VICTORY_HEAP_",
    "VICTORY_COPY_",
    "VICTORY_WIDE_",
    "VICTORY_WC_",
    "VICTORY_LIST_",
    "VICTORY_WAIT_",
    "VICTORY_LATE_",
    "VICTORY_UPLOAD_",
    "VICTORY_READBACK_",
    "VICTORY_RESIDENCY_",
    "VICTORY_SUBMIT_",
    "VICTORY_SEND_",
    "VICTORY_QUEUE_",
    "VICTORY_FRAMEGEN_",
    "VICTORY_DLSS_",
    "VICTORY_STREAMLINE_",
];

/// `VICTORY_WARM_MANIFEST`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Verify,
}

/// The words `VICTORY_WARM_MANIFEST` takes.
const WORDS: [&str; 9] = [
    "0", "off", "false", "no", "1", "on", "true", "yes", "verify",
];

/// `VICTORY_WARM_MANIFEST`'s mode: on unless an off word or `verify`; a value
/// that is none of [`WORDS`] warns and is on.
fn parse_mode(value: Option<&OsStr>) -> Mode {
    let word = value.map(|v| v.to_string_lossy().trim().to_ascii_lowercase());
    match word.as_deref() {
        Some("0" | "off" | "false" | "no") => Mode::Off,
        Some("verify") => Mode::Verify,
        Some(w) if !WORDS.contains(&w) => {
            tracing::warn!(value = w, "VICTORY_WARM_MANIFEST: not one of {WORDS:?}; on");
            Mode::On
        }
        _ => Mode::On,
    }
}

/// Pipelines passed over by the manifest, and entries `verify` found wrong.
pub(crate) static SKIPPED: AtomicU64 = AtomicU64::new(0);
pub(crate) static MISMATCHED: AtomicU64 = AtomicU64::new(0);

type Entries = HashMap<[u8; 16], [u8; 16]>;

struct Loaded {
    mode: Mode,
    path: PathBuf,
    identity: [u8; IDENTITY],
    state: Mutex<State>,
}

struct State {
    entries: Entries,
    /// Changed since the file was read or written.
    dirty: bool,
}

static MANIFEST: OnceLock<Option<Loaded>> = OnceLock::new();
/// One save at a time, in the order their contents were taken.
static FLUSHING: Mutex<()> = Mutex::new(());

fn state(loaded: &Loaded) -> std::sync::MutexGuard<'_, State> {
    loaded.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// The loaded manifest of this build, read once on first use (the early list or
/// the first note). `None` when off, without a library folder, or when the
/// executable cannot be read.
fn loaded() -> Option<&'static Loaded> {
    MANIFEST
        .get_or_init(|| {
            let mode = parse_mode(std::env::var_os("VICTORY_WARM_MANIFEST").as_deref());
            if mode == Mode::Off {
                tracing::info!("pipeline warm manifest: off (VICTORY_WARM_MANIFEST)");
                return None;
            }
            let dir = super::library::manifest_dir()?;
            let began = std::time::Instant::now();
            let identity = identity_now(&dir)?;
            let path = dir.join(FILE);
            let (entries, found) = match std::fs::read(&path) {
                Ok(bytes) => match decode(&bytes, &identity) {
                    Some(entries) => (entries, "this build's"),
                    None => (Entries::new(), "another build's, replaced at the next save"),
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => (Entries::new(), "none"),
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "pipeline warm manifest: not read, written anew");
                    (Entries::new(), "unreadable")
                }
            };
            let count = entries.len();
            let ms = began.elapsed().as_millis() as u64;
            if count > 0 {
                tracing::info!(entries = count, ?mode, ms, "pipeline warm manifest: loaded, pipelines with a blob on disk are passed over undescribed");
            } else {
                tracing::debug!(file = found, ?mode, ms, "pipeline warm manifest: no entries");
            }
            Some(Loaded { mode, path, identity, state: Mutex::new(State { entries, dirty: false }) })
        })
        .as_ref()
}

/// The mode of a loaded manifest; [`Mode::Off`] without one.
pub(crate) fn mode() -> Mode {
    loaded().map_or(Mode::Off, |l| l.mode)
}

/// The library name the manifest has for the title pipeline with `key`.
pub(crate) fn expected(key: &str) -> Option<String> {
    let loaded = loaded()?;
    let key = hex16(key)?;
    let name = *state(loaded).entries.get(&key)?;
    Some(to_hex(&name))
}

/// Whether the early/warm pass passes this pipeline over: the manifest is on,
/// has a name for it, and the library's blob is on disk to load. The caller
/// keeps the drawn hot subset and the confirmed producers resident regardless.
pub(crate) fn passes_over(key: &str) -> bool {
    mode() == Mode::On && expected(key).is_some() && super::library::blob_on_disk()
}

/// The title pipeline with `key` was made or loaded under the library name
/// `name` (`super::library::take_last_name`). A key or name that is not 32
/// lower-case hex digits is not kept.
pub(crate) fn note(key: &str, name: Option<String>) {
    let Some(loaded) = loaded() else { return };
    let mut state = state(loaded);
    if let Some(name) = name.as_deref()
        && note_into(&mut state.entries, key, name)
    {
        state.dirty = true;
    }
}

/// Puts `key`'s `name` in `entries`; whether that changed them.
fn note_into(entries: &mut Entries, key: &str, name: &str) -> bool {
    let (Some(key), Some(name)) = (hex16(key), hex16(name)) else {
        return false;
    };
    entries.insert(key, name) != Some(name)
}

/// Drops the entry of the title pipeline with `key`.
#[allow(dead_code)] // kept for parity with the reference; a refused build may forget its entry
pub(crate) fn forget(key: &str) {
    let (Some(loaded), Some(key)) = (loaded(), hex16(key)) else {
        return;
    };
    let mut state = state(loaded);
    if state.entries.remove(&key).is_some() {
        state.dirty = true;
    }
}

/// `verify`: whether the name the pipeline with `key` was described under
/// (`actual`) is the one the manifest has; a mismatch is counted and said.
pub(crate) fn verified(key: &str, expected: &str, actual: Option<&str>) -> bool {
    if actual == Some(expected) {
        return true;
    }
    let n = MISMATCHED.fetch_add(1, Ordering::Relaxed);
    if n < 16 {
        tracing::warn!(
            pipeline = key,
            expected,
            actual = actual.unwrap_or("none"),
            "pipeline warm manifest: an entry names another blob than the pipeline's (VICTORY_WARM_MANIFEST=verify), it is replaced"
        );
    }
    false
}

/// Writes the manifest if it changed (`super::library::save`): the number of
/// entries written, `None` without a manifest or a change. A failed write is
/// tried again at the next save.
pub(crate) fn flush() -> Option<io::Result<usize>> {
    let loaded = loaded()?;
    let _one = FLUSHING.lock().unwrap_or_else(|e| e.into_inner());
    let entries: Vec<([u8; 16], [u8; 16])> = {
        let mut state = state(loaded);
        if !state.dirty {
            return None;
        }
        state.dirty = false;
        state.entries.iter().map(|(k, v)| (*k, *v)).collect()
    };
    let count = entries.len();
    let bytes = encode(&loaded.identity, entries);
    match write_whole(&loaded.path, &bytes) {
        Ok(()) => {
            tracing::debug!(
                entries = count,
                skipped = SKIPPED.load(Ordering::Relaxed),
                mismatched = MISMATCHED.load(Ordering::Relaxed),
                "pipeline warm manifest: written"
            );
            Some(Ok(count))
        }
        Err(e) => {
            state(loaded).dirty = true;
            Some(Err(e))
        }
    }
}

/// The file's entries, if it is a manifest of `identity`.
fn decode(bytes: &[u8], identity: &[u8; IDENTITY]) -> Option<Entries> {
    if bytes.len() < HEADER
        || &bytes[..MAGIC.len()] != MAGIC
        || bytes[MAGIC.len()..HEADER] != identity[..]
    {
        return None;
    }
    let mut entries = Entries::new();
    // `chunks_exact` leaves a torn last record out.
    for record in bytes[HEADER..].chunks_exact(RECORD) {
        let (key, name) = record.split_at(16);
        if let (Ok(key), Ok(name)) = (key.try_into(), name.try_into()) {
            entries.insert(key, name);
        }
    }
    Some(entries)
}

/// The file of `entries` (in sorted order, so that one content is one file).
fn encode(identity: &[u8; IDENTITY], mut entries: Vec<([u8; 16], [u8; 16])>) -> Vec<u8> {
    entries.sort_unstable();
    let mut bytes = Vec::with_capacity(HEADER + entries.len() * RECORD);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(identity);
    for (key, name) in entries {
        bytes.extend_from_slice(&key);
        bytes.extend_from_slice(&name);
    }
    bytes
}

/// Writes `bytes` to a temporary name beside `path`, renamed over it when
/// whole: the file under `path` is always a whole one.
fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_file_name(format!("warm-manifest-v1.{}.tmp", std::process::id()));
    let written = File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_data()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// 32 lower-case hex digits as 16 bytes; `None` for anything else.
fn hex16(text: &str) -> Option<[u8; 16]> {
    let digits = text.as_bytes();
    if digits.len() != 32 {
        return None;
    }
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
        *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(bytes)
}

fn to_hex(bytes: &[u8; 16]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(32), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

/// What a library name follows from, beyond the title pipeline's key.
#[derive(Clone)]
struct Parts {
    /// The library's folder (adapter-scoped: adapter, driver).
    dir: Vec<u8>,
    /// The executable's hash: the translator, the host's description of a
    /// pipeline and every other compiled part.
    exe: [u8; 32],
    /// The translation's settings (`shader_cache::translation`); the
    /// translator's sources are in [`Parts::exe`].
    translation: [u8; 32],
    diagnostics: bool,
    /// The driver's version (0: unknown).
    driver: i64,
    /// What the static samplers' places in a name are this run
    /// (`super::samplers::order`).
    samplers: Vec<u8>,
    /// The loaded D3D12 runtime's modules: path, size and time.
    modules: [Vec<u8>; 2],
    /// The `VICTORY_` variables that may change a description.
    env: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Parts {
    fn identity(&self) -> [u8; IDENTITY] {
        let mut hash = blake3::Hasher::new();
        let mut part = |bytes: &[u8]| {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        part(VERSION);
        part(&self.dir);
        part(&self.exe);
        part(&self.translation);
        part(&[u8::from(self.diagnostics)]);
        part(&self.driver.to_le_bytes());
        part(&self.samplers);
        for module in &self.modules {
            part(module);
        }
        part(&(self.env.len() as u64).to_le_bytes());
        for (key, value) in &self.env {
            part(key);
            part(value);
        }
        *hash.finalize().as_bytes()
    }
}

/// This run's identity, `None` (no manifest) if the executable cannot be read.
fn identity_now(dir: &Path) -> Option<[u8; IDENTITY]> {
    let exe = match exe_hash() {
        Ok(exe) => exe,
        Err(e) => {
            tracing::warn!(error = %e, "pipeline warm manifest: off, the executable cannot be read");
            return None;
        }
    };
    let parts = Parts {
        dir: dir.as_os_str().as_encoded_bytes().to_vec(),
        exe,
        translation: crate::shader_cache::translation(),
        diagnostics: cfg!(feature = "diagnostics"),
        driver: crate::host::host().map_or(0, |h| h.driver()),
        samplers: super::samplers::order(),
        modules: [module("d3d12.dll"), module("D3D12Core.dll")],
        env: blob_env(std::env::vars_os()),
    };
    Some(parts.identity())
}

fn exe_hash() -> io::Result<[u8; 32]> {
    let file = File::open(std::env::current_exe()?)?;
    let mut hash = blake3::Hasher::new();
    hash.update_reader(file)?;
    Ok(*hash.finalize().as_bytes())
}

/// The loaded module `name`: its path, size and modification time, or that
/// it is not loaded.
fn module(name: &str) -> Vec<u8> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    const ROOM: usize = 32_768;
    let mut out = name.as_bytes().to_vec();
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: a terminated name; no reference is taken.
    let handle = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if handle.is_null() {
        out.extend_from_slice(b": not loaded");
        return out;
    }
    let mut path = vec![0u16; ROOM];
    // SAFETY: a module's handle and a buffer of the length given.
    let length = unsafe { GetModuleFileNameW(handle, path.as_mut_ptr(), ROOM as u32) } as usize;
    let Some(path) = path
        .get(..length)
        .filter(|p| !p.is_empty() && p.len() < ROOM)
    else {
        out.extend_from_slice(b": no path");
        return out;
    };
    let path = PathBuf::from(OsString::from_wide(path));
    out.extend_from_slice(b": ");
    out.extend_from_slice(path.as_os_str().as_encoded_bytes());
    match std::fs::metadata(&path) {
        Ok(meta) => {
            out.extend_from_slice(&meta.len().to_le_bytes());
            let time = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            out.extend_from_slice(&time.map_or(0, |t| t.as_nanos()).to_le_bytes());
        }
        Err(e) => out.extend_from_slice(format!(" unreadable {:?}", e.kind()).as_bytes()),
    }
    out
}

/// Whether the variable `key` may change what a pipeline is described as.
fn affects_identity(key: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    key.starts_with("VICTORY_")
        && !RUNTIME_ONLY.contains(&key.as_str())
        && !RUNTIME_ONLY_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Those of `vars` that [`affects_identity`], sorted by name and value.
fn blob_env(vars: impl Iterator<Item = (OsString, OsString)>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut env: Vec<_> = vars
        .filter(|(key, _)| affects_identity(key))
        .map(|(key, value)| {
            (
                key.as_encoded_bytes().to_vec(),
                value.as_encoded_bytes().to_vec(),
            )
        })
        .collect();
    env.sort();
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        Parts {
            dir: b"C:/cache/pipelines/adapters/hardware-10de-xxxx".to_vec(),
            exe: [1; 32],
            translation: [2; 32],
            diagnostics: false,
            driver: 61664,
            samplers: b"static samplers in one order, made first\n".to_vec(),
            modules: [
                b"d3d12.dll: C:/w/d3d12.dll".to_vec(),
                b"D3D12Core.dll: not loaded".to_vec(),
            ],
            env: vec![(b"VICTORY_X".to_vec(), b"1".to_vec())],
        }
    }

    fn name(n: u8) -> [u8; 16] {
        [n; 16]
    }

    #[test]
    fn every_part_changes_the_identity() {
        type Flip = fn(&mut Parts);
        let flips: [(&str, Flip); 12] = [
            ("dir", |p| p.dir.push(b'2')),
            ("exe", |p| p.exe[31] ^= 1),
            ("translation settings", |p| p.translation[0] ^= 1),
            ("diagnostics", |p| p.diagnostics = true),
            ("driver version", |p| p.driver = 61665),
            ("driver unknown", |p| p.driver = 0),
            ("samplers", |p| p.samplers.push(b'!')),
            ("d3d12", |p| p.modules[0].push(b'!')),
            ("d3d12core", |p| {
                p.modules[1] = b"D3D12Core.dll: C:/w/D3D12Core.dll".to_vec()
            }),
            ("env value", |p| p.env[0].1 = b"2".to_vec()),
            ("env added", |p| {
                p.env.push((b"VICTORY_Y".to_vec(), b"1".to_vec()))
            }),
            ("env split", |p| {
                p.env[0] = (b"VICTORY_X1".to_vec(), Vec::new())
            }),
        ];
        let base = parts().identity();
        assert_eq!(base, parts().identity(), "deterministic");
        let mut seen = std::collections::HashSet::from([base]);
        for (label, flip) in flips {
            let mut p = parts();
            flip(&mut p);
            assert!(
                seen.insert(p.identity()),
                "{label} did not change the identity"
            );
        }
    }

    #[test]
    fn the_file_round_trips_and_reads_safely() {
        let identity = [7u8; IDENTITY];
        let entries = vec![(name(1), name(2)), (name(3), name(4)), (name(5), name(6))];
        let bytes = encode(&identity, entries.clone());
        assert_eq!(bytes.len(), HEADER + 3 * RECORD);
        assert_eq!(&bytes[..8], MAGIC);
        let expected: Entries = entries.iter().copied().collect();
        assert_eq!(decode(&bytes, &identity), Some(expected.clone()));
        // Sorted: one content is one file.
        assert_eq!(
            bytes,
            encode(&identity, entries.iter().rev().copied().collect())
        );

        // A torn last record is left out.
        let mut torn = bytes.clone();
        torn.extend_from_slice(&[9; RECORD - 1]);
        assert_eq!(decode(&torn, &identity), Some(expected.clone()));

        // Another build's, another format's, or no manifest at all.
        assert_eq!(decode(&bytes, &[8u8; IDENTITY]), None);
        let mut magic = bytes.clone();
        magic[0] ^= 1;
        assert_eq!(decode(&magic, &identity), None);
        assert_eq!(decode(&bytes[..HEADER - 1], &identity), None);
        assert_eq!(decode(&bytes[..HEADER], &identity), Some(Entries::new()));

        // Of two records of one key, the later wins.
        let mut twice = bytes.clone();
        twice.extend_from_slice(&name(3));
        twice.extend_from_slice(&name(9));
        assert_eq!(
            decode(&twice, &identity).unwrap().get(&name(3)),
            Some(&name(9))
        );

        // Written whole (temp + rename) and read back; no temporary left.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        write_whole(&path, &bytes).unwrap();
        write_whole(&path, &twice).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), twice);
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no temporary file left"
        );
    }

    #[test]
    fn only_32_hex_digit_keys_and_names_are_kept() {
        let key = "0123456789abcdef0123456789abcdef";
        let name = "fedcba9876543210fedcba9876543210";
        assert_eq!(hex16(key).map(|b| to_hex(&b)).as_deref(), Some(key));
        let mut entries = Entries::new();
        assert!(note_into(&mut entries, key, name));
        assert!(
            !note_into(&mut entries, key, name),
            "the same entry is no change"
        );
        for bad in [
            "",
            "abc",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789abcdef",
            "0123456789abcdef0123456789abcdeg",
        ] {
            assert_eq!(hex16(bad), None, "{bad:?}");
            assert!(!note_into(&mut entries, bad, name));
            assert!(!note_into(&mut entries, key, bad));
        }
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries.get(&hex16(key).unwrap()).map(to_hex).as_deref(),
            Some(name)
        );
    }

    #[test]
    fn the_switch_reads_off_verify_and_on() {
        let mode = |value: Option<&str>| parse_mode(value.map(OsStr::new));
        for off in ["0", "off", "OFF", " false ", "no", "No", "0\r"] {
            assert_eq!(mode(Some(off)), Mode::Off, "{off:?}");
        }
        assert_eq!(mode(Some("verify")), Mode::Verify);
        assert_eq!(mode(Some(" Verify")), Mode::Verify);
        for on in [
            None,
            Some("1"),
            Some(""),
            Some(" "),
            Some("on"),
            Some("TRUE"),
            Some("yes"),
        ] {
            assert_eq!(mode(on), Mode::On, "{on:?}");
        }
        for bogus in ["2", "disabled", "verify-all"] {
            assert_eq!(mode(Some(bogus)), Mode::On, "{bogus:?}");
        }
    }

    #[test]
    fn the_environment_leaves_out_runtime_knobs() {
        let vars = [
            "VICTORY_PRELOAD",
            "VICTORY_PRELOAD_THREADS",
            "VICTORY_KEEP_DRAWN_PIPELINES",
            "VICTORY_QUAD_PREWARM",
            "VICTORY_QUAD_VARIANT_WAIT",
            "VICTORY_PIPELINE_WAIT_MS",
            "VICTORY_PIPELINE_HOLD_PRIORITY",
            "VICTORY_LIBRARY_KEEP_MB",
            "VICTORY_LOG",
            "VICTORY_LOG_FILE",
            "VICTORY_GPU_TIMING",
            "VICTORY_WARM_MANIFEST",
            "victory_log",
            "PATH",
            "VICTORYX",
            "VICTORY_SHADER_OPT",
            "VICTORY_ALPHA_TO_COVERAGE",
            "VICTORY_NARROW_TEX",
            "VICTORY_THIN",
            "VICTORY_ASK_SPREAD",
        ];
        let env = blob_env(
            vars.iter()
                .rev()
                .map(|k| (OsString::from(k), OsString::from("v"))),
        );
        let names: Vec<&[u8]> = env.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(
            names,
            [&b"VICTORY_ALPHA_TO_COVERAGE"[..], b"VICTORY_SHADER_OPT"]
        );
    }

    /// No runtime knob, by name or prefix, leaves out of the identity a variable
    /// a library name follows from: every translator switch and the known
    /// description inputs. This is the completeness guard (as
    /// `shader_cache::every_switch_of_the_translator_is_in_the_key`).
    #[test]
    fn runtime_knobs_never_name_a_description_input() {
        let read: Vec<&str> = victory_shader::emit::SWITCHES
            .split(',')
            .filter(|s| !s.is_empty())
            .collect();
        assert!(
            read.contains(&"VICTORY_WAVE_WIDE"),
            "the translator's switches are listed"
        );
        // Every switch the translator reads must affect the identity.
        for name in &read {
            assert!(
                affects_identity(OsStr::new(name)),
                "{name} is left out of the identity"
            );
            assert!(
                !RUNTIME_ONLY.contains(name),
                "{name} is listed as runtime-only"
            );
        }
        // The description inputs outside the translator (host description,
        // library, sampler order, intentional skipping) must affect it too.
        const DESCRIPTION: &[&str] = &[
            "VICTORY_ALPHA_TO_COVERAGE",
            "VICTORY_ROOT_SRV_DIRECT",
            "VICTORY_PC_DXC",
            "VICTORY_LIBRARY",
            "VICTORY_LIBRARY_DIR",
            "VICTORY_LIBRARY_STATIC_SAMPLERS",
            "VICTORY_SAMPLER_ORDER",
            "VICTORY_SKIP_PIPELINES",
            "VICTORY_HAIR",
            "VICTORY_RAYS",
            "VICTORY_BVH_BUILDER",
            "VICTORY_ACTIVATE_RAYS",
            "VICTORY_RT_RESOLVE",
            "VICTORY_RT_SKIP_DEAD",
            "VICTORY_SHADER_OPT",
            "VICTORY_HOST_FLOAT",
            "VICTORY_RDNA_FLOAT",
        ];
        for name in DESCRIPTION {
            assert!(
                affects_identity(OsStr::new(name)),
                "{name} is left out of the identity"
            );
        }
        // Every runtime-only name is excluded, and is not a translator switch.
        for knob in RUNTIME_ONLY {
            assert!(!affects_identity(OsStr::new(knob)), "{knob}");
            assert!(
                !read.contains(&knob),
                "{knob} is a translator switch but listed runtime-only"
            );
        }
    }

    /// The hot-path A/B families must not reset the manifest: a comparison run
    /// flips them and the warm entries stay reusable.
    #[test]
    fn the_hot_path_ab_flags_do_not_reset_the_manifest() {
        for name in [
            "VICTORY_NARROW_ACCESS",
            "VICTORY_NARROW_TEX",
            "VICTORY_NARROW_WAR",
            "VICTORY_THIN",
            "VICTORY_THIN_VIEWS",
            "VICTORY_THIN_LOOKUPS",
            "VICTORY_ASK_SPREAD",
            "VICTORY_ASK_NEAR",
            "VICTORY_GUARD_HOT",
            "VICTORY_LAND_THREADS",
            "VICTORY_TEXTURE_HOT",
            "VICTORY_CARD_METER",
            "VICTORY_PRELOAD_THREADS",
            "VICTORY_KEEP_DRAWN_PIPELINES",
            "VICTORY_QUAD_PREWARM",
            "VICTORY_QUAD_VARIANT_WAIT",
            "VICTORY_WARM_MANIFEST",
            "VICTORY_LOG",
        ] {
            assert!(
                !affects_identity(OsStr::new(name)),
                "{name} would reset the manifest on every A/B"
            );
        }
        // A runtime-only flag does not change the identity; a build/driver change does.
        let base = parts();
        let bytes = encode(&base.identity(), vec![(name(1), name(2))]);
        let mut recording = base.clone();
        recording.env.extend(blob_env(
            [(OsString::from("VICTORY_NARROW_TEX"), OsString::from("1"))].into_iter(),
        ));
        assert!(
            decode(&bytes, &recording.identity()).is_some(),
            "a runtime flag invalidated the manifest"
        );
        let mut rebuilt = base.clone();
        rebuilt.exe[0] ^= 1;
        assert!(
            decode(&bytes, &rebuilt.identity()).is_none(),
            "a build change must invalidate the manifest"
        );
        let mut driver = base.clone();
        driver.driver += 1;
        assert!(
            decode(&bytes, &driver.identity()).is_none(),
            "a driver change must invalidate the manifest"
        );
    }

    #[test]
    fn verify_counts_and_says_a_mismatch_once_per_entry() {
        let key = "0123456789abcdef0123456789abcdef";
        let expected = "fedcba9876543210fedcba9876543210";
        assert!(verified(key, expected, Some(expected)));
        let before = MISMATCHED.load(Ordering::Relaxed);
        assert!(!verified(
            key,
            expected,
            Some("00112233445566778899aabbccddeeff")
        ));
        assert!(!verified(key, expected, None));
        assert!(MISMATCHED.load(Ordering::Relaxed) >= before + 2);
    }
}
