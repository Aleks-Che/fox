//! `victory zip-logs`: bundles the latest logs and settings into a single
//! `.zip` with the user's own profile path and common profile paths redacted in
//! text entries. Store (uncompressed) zip written by hand: no dependencies.
//!
//! Redaction and the zip writer are ported from larp-main
//! (`apps/larp/src/ziplogs.rs`, GPL-3.0-or-later); the sources are ours.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

// Wine's Windows user can differ from the host account. Match the profile
// directory itself, including mixed separators and escaped log paths.
fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    let sep = ['/', '\\'];
    for (i, _) in input.match_indices(sep) {
        if i < copied {
            continue;
        }
        // Only absolute paths. Leave ordinary asset folders like data/users/ intact.
        if input[..i]
            .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\'))
        {
            continue;
        }
        if input[i..].starts_with("//")
            && (input[..i].ends_with("http:") || input[..i].ends_with("https:"))
        {
            continue;
        }
        let path = input[i..].trim_start_matches(sep);
        let Some(end) = path.find(sep) else { continue };
        let root = &path[..end];
        if !root.eq_ignore_ascii_case("Users") && !root.eq_ignore_ascii_case("home") {
            continue;
        }
        let rest = path[end..].trim_start_matches(sep);
        let user = rest
            .split(['/', '\\', '"', '\r', '\n', '\t', '\0'])
            .next()
            .unwrap_or_default();
        // Preserve a trailing diagnostic. A space alone can be part of the name.
        let user = user.split_once(": ").map_or(user, |(name, _)| name);
        if user.is_empty() || matches!(user, "." | ".." | "<user>") {
            continue;
        }
        let start = input.len() - rest.len();
        out.push_str(&input[copied..start]);
        out.push_str("<user>");
        copied = start + user.len();
    }
    out.push_str(&input[copied..]);
    out
}

/// The components of a profile folder's path (`D:\Profiles\Alice` gives
/// `D:`, `Profiles`, `Alice`), for [`redact_profile`]; `None` for a path
/// with no folder above its last component, where there is nothing to tell
/// the profile's name from any other word.
fn profile_components(profile: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = profile
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    (parts.len() >= 2).then_some(parts)
}

/// Where `component` ends in `text` if `text` starts with it, compared
/// without regard to case.
fn component_end(text: &str, component: &str) -> Option<usize> {
    let mut rest = text.char_indices();
    let mut end = 0;
    for wanted in component.chars() {
        let (at, found) = rest.next()?;
        if !found.to_lowercase().eq(wanted.to_lowercase()) {
            return None;
        }
        end = at + found.len_utf8();
    }
    Some(end)
}

/// Whether a path component can end where `rest` begins: at the end of the
/// text, at a separator, or at a character that closes a path in a log
/// line. A letter, a digit or another character of a name means a longer
/// name that only starts alike (`Alice2`, `Alice.bak`), which is not the
/// profile's.
fn ends_component(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some('.') => chars.next().is_none_or(char::is_whitespace),
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '\\' | '"' | '\'' | '\0' | ':' | ',' | ';' | ')' | ']' | '}' | '<' | '>' | '|' | '?' | '*'
                )
        }
    }
}

/// `input` with the last component of the user's own profile folder
/// replaced by `<user>` wherever the folder's whole path is written:
/// in any case, with either separator, and with separators doubled as an
/// escaped path has them. [`sanitize_text`] knows a profile by the folder
/// above it (`Users`, `home`); this one knows the folder Windows gives
/// (`USERPROFILE`), which can be anywhere (`D:\Profiles\Alice`) and need not
/// be named as the account is.
fn redact_profile(input: &str, profile: &str) -> String {
    let Some(parts) = profile_components(profile) else {
        return input.to_owned();
    };
    let sep = ['/', '\\'];
    let mut out = String::with_capacity(input.len());
    let mut copied = 0;
    for (start, _) in input.char_indices() {
        if start < copied {
            continue;
        }
        // Not in the middle of a longer word (`XD:\Profiles\Alice`).
        if input[..start].ends_with(char::is_alphanumeric) {
            continue;
        }
        let mut at = start;
        let mut name = start;
        let mut matched = true;
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                let after = input[at..].trim_start_matches(sep);
                if after.len() == input.len() - at {
                    matched = false;
                    break;
                }
                at = input.len() - after.len();
            }
            name = at;
            match component_end(&input[at..], part) {
                Some(len) => at += len,
                None => {
                    matched = false;
                    break;
                }
            }
        }
        if matched && ends_component(&input[at..]) {
            out.push_str(&input[copied..name]);
            out.push_str("<user>");
            copied = at;
        }
    }
    out.push_str(&input[copied..]);
    out
}

/// The user's profile folder as Windows gives it (`USERPROFILE`), read once.
fn own_profile() -> Option<&'static str> {
    static PROFILE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PROFILE
        .get_or_init(|| std::env::var("USERPROFILE").ok().filter(|p| !p.trim().is_empty()))
        .as_deref()
}

/// Every redaction of a text entry: the user's own profile folder by its
/// exact path ([`redact_profile`]), then profile folders by where they
/// lie ([`sanitize_text`]).
fn redact(input: &str, profile: Option<&str>) -> String {
    match profile {
        Some(profile) => sanitize_text(&redact_profile(input, profile)),
        None => sanitize_text(input),
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// The text of a log or settings file whatever its encoding: UTF-16 by its
/// byte order mark (LE or BE), UTF-8 without its mark, and anything else as
/// UTF-8 with the bytes that are not UTF-8 replaced, so no file is left out of
/// the zip for its encoding. A UTF-16 file cut off after an odd byte ends
/// in U+FFFD for it.
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| {
        let words = rest.chunks_exact(2).map(|c| word([c[0], c[1]]));
        let mut text: String = char::decode_utf16(words)
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect();
        if !rest.len().is_multiple_of(2) {
            text.push('\u{FFFD}');
        }
        text
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// A file larger than this is left out: a diagnostic bundle, not an archive.
const MAX_FILE: u64 = 32 * 1024 * 1024;
/// Maximum size for pipeline note files beside compiled pipelines (`8 MiB`).
const PIPELINE_NOTE_MAX: u64 = 8 * 1024 * 1024;
/// Pipeline note text files bundled from `cache/pipelines/` when present.
const PIPELINE_NOTES: [&str; 3] = [
    "drawn-pipelines.txt",
    "static-samplers.txt",
    "quad-pipelines.txt",
];
/// Diagnostic config files bundled from candidate folders when present.
const CONFIG_FILES: [&str; 4] = [
    "victory-launcher.toml",
    "bindings.ini",
    "controls.ini",
    "live.toml",
];

/// Adds the file at `path`, decoded ([`decode_text`]) and redacted
/// ([`redact`]), to `entries` as `zip_name` if it is a regular file of at most
/// `max_bytes`; a file that cannot be read, or one already in the bundle under
/// that name, is left out.
fn add_text_file_with_limit(
    entries: &mut Vec<(String, Vec<u8>)>,
    zip_name: String,
    path: &Path,
    max_bytes: u64,
) {
    if entries.iter().any(|(n, _)| *n == zip_name) {
        return;
    }
    let Ok(meta) = fs::metadata(path) else { return };
    if !meta.is_file() || meta.len() > max_bytes {
        return;
    }
    if let Ok(bytes) = fs::read(path) {
        let clean = redact(&decode_text(&bytes), own_profile());
        entries.push((zip_name, clean.into_bytes()));
    }
}

/// Adds the file at `path`, decoded ([`decode_text`]) and redacted
/// ([`redact`]), to `entries` as `zip_name`; a file that cannot be read, or
/// one already in the bundle under that name, is left out.
fn add_text_file(entries: &mut Vec<(String, Vec<u8>)>, zip_name: String, path: &Path) {
    add_text_file_with_limit(entries, zip_name, path, MAX_FILE);
}

/// Chooses a fresh archive name without replacing an earlier diagnostic bundle.
fn next_zip_path(out_dir: &Path, stamp: u64) -> PathBuf {
    let first = out_dir.join(format!("victory-logs-{stamp}.zip"));
    if !first.exists() {
        return first;
    }
    for suffix in 1u64.. {
        let candidate = out_dir.join(format!("victory-logs-{stamp}-{suffix}.zip"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("the finite directory cannot contain every u64 suffix")
}

/// Rejects entries whose size, or the running archive offset they push past
/// `u32::MAX`, cannot be represented in a 32-bit zip, instead of silently
/// truncating them in the headers. Pure: takes `(name, len)` pairs, no data.
fn validate_zip_sizes(entries: &[(&str, usize)]) -> Result<()> {
    // The EOCD entry counts are 16-bit fields.
    if entries.len() > usize::from(u16::MAX) {
        anyhow::bail!(
            "zip has {} entries, more than the u16::MAX ({}) a classic zip can hold",
            entries.len(),
            u16::MAX
        );
    }
    let mut offset: u64 = 0;
    // Central directory bytes: 46-byte header + name, per entry. The EOCD
    // central-directory size is a 32-bit field.
    let mut central: u64 = 0;
    for (name, len) in entries {
        let len = u64::try_from(*len).unwrap_or(u64::MAX);
        let name_len = u64::try_from(name.len()).unwrap_or(u64::MAX);
        // The local and central headers write the name length as u16.
        if name_len > u64::from(u16::MAX) {
            anyhow::bail!(
                "zip entry {name:?} has a name of {name_len} bytes, longer than u16::MAX ({})",
                u16::MAX
            );
        }
        // Local header (30 bytes) + name + data, the bytes this entry adds.
        // Saturating: a fabricated len near usize::MAX must not overflow here.
        let entry = 30u64.saturating_add(name_len).saturating_add(len);
        offset = offset.saturating_add(entry);
        central = central.saturating_add(46u64.saturating_add(name_len));
        if len > u32::MAX as u64 || offset > u32::MAX as u64 {
            anyhow::bail!(
                "zip entry {name:?} does not fit in a 32-bit zip (size {len} bytes, running offset {offset})"
            );
        }
    }
    // The EOCD central-directory size is a 32-bit field.
    if central > u32::MAX as u64 {
        anyhow::bail!(
            "zip central directory would be {central} bytes, larger than u32::MAX ({})",
            u32::MAX
        );
    }
    Ok(())
}

fn write_zip(dest: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    let sizes: Vec<(&str, usize)> = entries.iter().map(|(n, d)| (n.as_str(), d.len())).collect();
    validate_zip_sizes(&sizes)?;
    // create_new closes the race between choosing a free name and creating it.
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .with_context(|| format!("creating {}", dest.display()))?;
    let mut central = Vec::new();
    let mut offset = 0u32;

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        // Checked above by validate_zip_sizes: both fit in u32.
        let size = u32::try_from(data.len()).expect("entry size validated before writing");

        // Local file header
        let mut local = Vec::with_capacity(30 + name_bytes.len());
        local.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes()); // version needed
        const UTF8_NAMES: u16 = 1 << 11;
        local.extend_from_slice(&UTF8_NAMES.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // method = Store
        local.extend_from_slice(&0u16.to_le_bytes()); // mod time
        local.extend_from_slice(&0u16.to_le_bytes()); // mod date
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // extra len
        local.extend_from_slice(name_bytes);

        f.write_all(&local)?;
        f.write_all(data)?;

        // Central directory header
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&UTF8_NAMES.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // method = Store
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);

        // Checked above: the running offset cannot exceed u32::MAX.
        offset += u32::try_from(local.len() + data.len()).expect("entry size validated before writing");
    }

    let cd_offset = offset;
    // Checked above by validate_zip_sizes: fits in u32.
    let cd_size = u32::try_from(central.len()).expect("central directory size validated before writing");
    f.write_all(&central)?;

    // End of central directory record
    // Checked above by validate_zip_sizes: fits in u16.
    let count = u16::try_from(entries.len()).expect("entry count validated before writing");
    f.write_all(&0x0605_4B50u32.to_le_bytes())?;
    f.write_all(&0u16.to_le_bytes())?;
    f.write_all(&0u16.to_le_bytes())?;
    f.write_all(&count.to_le_bytes())?;
    f.write_all(&count.to_le_bytes())?;
    f.write_all(&cd_size.to_le_bytes())?;
    f.write_all(&cd_offset.to_le_bytes())?;
    f.write_all(&0u16.to_le_bytes())?;
    Ok(())
}

/// Writes an archive without losing a name if another collector wins the race.
fn write_zip_unique(out_dir: &Path, stamp: u64, entries: &[(String, Vec<u8>)]) -> Result<PathBuf> {
    loop {
        let dest = next_zip_path(out_dir, stamp);
        match write_zip(&dest, entries) {
            Ok(()) => return Ok(dest),
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|io_error| io_error.kind() == io::ErrorKind::AlreadyExists)
                }) =>
            {
                // Another process created this candidate after next_zip_path checked it.
            }
            Err(error) => return Err(error),
        }
    }
}

/// Where to look for our logs and settings: beside our own executable (the
/// launcher's folder), the current directory, and the per-user data folders.
fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        for name in ["VIctory", "victory"] {
            let dir = PathBuf::from(&local).join(name);
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Adds the logs and settings of one folder. Only our own files: every `*.log`,
/// `victory-launcher.toml`, `bindings.ini`, `controls.ini`, and `live.toml` (a
/// build file like `Cargo.toml` is not a diagnostic and is never bundled). Also
/// checks a `logs/` child folder if present.
fn add_dir(entries: &mut Vec<(String, Vec<u8>)>, dir: &Path) {
    let is_config = |name: &str| {
        CONFIG_FILES
            .iter()
            .any(|wanted| name.eq_ignore_ascii_case(wanted))
    };
    if let Ok(listed) = fs::read_dir(dir) {
        let mut files: Vec<PathBuf> = listed
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                        is_config(name)
                            || Path::new(name)
                                .extension()
                                .is_some_and(|e| e.eq_ignore_ascii_case("log"))
                    })
            })
            .collect();
        files.sort();
        for path in files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let zip_name = if is_config(name) {
                format!("config/{name}")
            } else {
                format!("logs/{name}")
            };
            add_text_file(entries, zip_name, &path);
        }
    }
    let logs_sub = dir.join("logs");
    if let Ok(listed) = fs::read_dir(&logs_sub) {
        let mut files: Vec<PathBuf> = listed
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                        name.eq_ignore_ascii_case("play.log.err")
                            || Path::new(name)
                                .extension()
                                .is_some_and(|e| e.eq_ignore_ascii_case("log"))
                    })
            })
            .collect();
        files.sort();
        for path in files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            add_text_file(entries, format!("logs/{name}"), &path);
        }
    }
}

/// Adds an explicit `--play-log <PATH>` file as `launcher/play.log` (decoded
/// and redacted). Errors if the path does not name a regular file.
fn add_play_log(entries: &mut Vec<(String, Vec<u8>)>, path: &Path) -> Result<()> {
    let meta = fs::metadata(path)
        .with_context(|| format!("reading the launcher play log {}", path.display()))?;
    anyhow::ensure!(
        meta.is_file(),
        "play log is not a regular file: {}",
        path.display()
    );
    anyhow::ensure!(
        meta.len() <= MAX_FILE,
        "play log {} is larger than {} MiB",
        path.display(),
        MAX_FILE >> 20
    );
    let bytes = fs::read(path)
        .with_context(|| format!("reading the launcher play log {}", path.display()))?;
    let clean = redact(&decode_text(&bytes), own_profile());
    entries.push(("launcher/play.log".to_owned(), clean.into_bytes()));
    Ok(())
}

/// Pipeline directories to inspect for `drawn-pipelines.txt` and companion notes.
fn candidate_pipeline_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    for var in ["VICTORY_PIPELINE_CACHE_DIR", "VICTORY_LIBRARY_DIR"] {
        if let Some(dir) = std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
        {
            push(dir);
        }
    }
    if let Ok(cfg) = victory_core::Config::load() {
        push(cfg.cache_dir.join("pipelines"));
    }
    for base in candidate_dirs() {
        push(base.join("cache").join("pipelines"));
    }
    dirs
}

/// Adds `cache/pipelines/drawn-pipelines.txt` (and companion pipeline notes) from
/// the first directory in `dirs` that contains each file, skipping files larger
/// than [`PIPELINE_NOTE_MAX`] (8 MiB).
fn add_pipeline_notes(entries: &mut Vec<(String, Vec<u8>)>, dirs: &[PathBuf]) {
    for name in PIPELINE_NOTES {
        if let Some(path) = dirs.iter().map(|dir| dir.join(name)).find(|p| p.is_file()) {
            add_text_file_with_limit(
                entries,
                format!("cache/pipelines/{name}"),
                &path,
                PIPELINE_NOTE_MAX,
            );
        }
    }
}

/// Adds `stalls.log` and `crashes.log` from a data directory root and its
/// per-title subdirectories (such as `<data_dir>\7952987A\`).
fn add_data_logs(entries: &mut Vec<(String, Vec<u8>)>, data_dir: &Path) {
    let add_named = |entries: &mut Vec<(String, Vec<u8>)>, prefix: Option<&str>, file: &str, path: &Path| {
        if !path.is_file() {
            return;
        }
        let primary = format!("logs/{file}");
        let zip_name = if !entries.iter().any(|(n, _)| *n == primary) {
            primary
        } else if let Some(tag) = prefix {
            format!("logs/{tag}-{file}")
        } else {
            return;
        };
        add_text_file(entries, zip_name, path);
    };

    for file in ["stalls.log", "crashes.log"] {
        add_named(entries, None, file, &data_dir.join(file));
    }

    // Prefer the known title folder (`7952987A`) first, then any other title
    // subdirectories under `data_dir` in deterministic sorted order.
    let mut subdirs: Vec<PathBuf> = Vec::new();
    let known = data_dir.join("7952987A");
    if known.is_dir() {
        subdirs.push(known);
    }
    if let Ok(listed) = fs::read_dir(data_dir) {
        let mut others: Vec<PathBuf> = listed
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !subdirs.contains(p))
            .collect();
        others.sort();
        subdirs.extend(others);
    }
    for sub in subdirs {
        let tag = sub.file_name().and_then(|n| n.to_str());
        for file in ["stalls.log", "crashes.log"] {
            add_named(entries, tag, file, &sub.join(file));
        }
    }
}

/// Data directories that may hold `stalls.log` and `crashes.log` (root or
/// under a `<title_id>` folder like `7952987A`).
fn candidate_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Ok(cfg) = victory_core::Config::load() {
        push(cfg.data_dir);
    }
    if let Some(dir) = std::env::var_os("VICTORY_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        push(dir);
    }
    for base in candidate_dirs() {
        push(base.join("data"));
    }
    dirs
}

/// A short run summary: what we are, and which switches were set (names only).
fn summary(stamp: u64) -> String {
    let mut text = format!(
        "victory {} ({}, {})\ncollected: {stamp} (unix seconds)\nhost: {} {}\n",
        env!("VICTORY_VERSION"),
        env!("VICTORY_GIT_COMMIT"),
        env!("VICTORY_GIT_DATE"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let mut switches: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| name.starts_with("VICTORY_"))
        .collect();
    switches.sort();
    switches.dedup();
    text.push_str("set VICTORY_* switches (names only): ");
    text.push_str(&switches.join(", "));
    text.push('\n');
    text
}

pub fn run(out: Option<PathBuf>, play_log: Option<PathBuf>) -> Result<()> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    if let Some(path) = play_log.as_deref() {
        add_play_log(&mut entries, path)?;
    }
    for dir in candidate_dirs() {
        add_dir(&mut entries, &dir);
    }
    for data_dir in candidate_data_dirs() {
        add_data_logs(&mut entries, &data_dir);
        for name in ["bindings.ini", "controls.ini", "live.toml"] {
            add_text_file(
                &mut entries,
                format!("config/{name}"),
                &data_dir.join("7952987A").join(name),
            );
        }
    }
    if let Some(path) = std::env::var_os("VICTORY_CONTROLS_FILE").map(PathBuf::from) {
        add_text_file(&mut entries, "config/controls.txt".to_owned(), &path);
    }
    if let Some(path) = std::env::var_os("VICTORY_CONTROLS_INI").map(PathBuf::from) {
        add_text_file(&mut entries, "config/controls.ini".to_owned(), &path);
    }
    add_pipeline_notes(&mut entries, &candidate_pipeline_dirs());
    entries.push((
        "summary.txt".to_owned(),
        redact(&summary(stamp), own_profile()).into_bytes(),
    ));

    let out_dir = out.unwrap_or_else(|| {
        candidate_dirs()
            .into_iter()
            .next()
            .unwrap_or_else(|| PathBuf::from("."))
    });
    fs::create_dir_all(&out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
    let path = write_zip_unique(&out_dir, stamp, &entries)?;
    let size: usize = entries.iter().map(|(_, data)| data.len()).sum();
    println!("{}", path.display());
    for (name, data) in &entries {
        println!("  {name}: {} bytes", data.len());
    }
    println!("{} files, {size} bytes of text", entries.len());
    println!("Review the ZIP before sharing: redaction is best-effort.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_profile_components_without_relying_on_the_process_username() {
        for (input, expected) in [
            (r"D:\uSeRs\Example Name\logs", r"D:\uSeRs\<user>\logs"),
            (r"C:/Users/Tést-user\cache", r"C:/Users/<user>\cache"),
            (r"Z:\home\host-user\game", r"Z:\home\<user>\game"),
            (
                r#"{"path":"C:\\Users\\Example\\file"}"#,
                r#"{"path":"C:\\Users\\<user>\\file"}"#,
            ),
            ("a=/home/x/a b=/home/y/b", "a=/home/<user>/a b=/home/<user>/b"),
            ("\"/home/Example Name\"\r\nnext", "\"/home/<user>\"\r\nnext"),
        ] {
            assert_eq!(sanitize_text(input), expected);
            assert_eq!(sanitize_text(expected), expected);
        }
    }

    #[test]
    fn preserves_unrelated_diagnostics() {
        assert_eq!(
            sanitize_text(r"C:\Users\Example Name: access denied"),
            r"C:\Users\<user>: access denied"
        );
        assert_eq!(
            sanitize_text("https://users/example/log"),
            "https://users/example/log"
        );
        let input = r"data/users/mesh /home/../lib D:\UsersBackup\file C:\Users\";
        assert_eq!(sanitize_text(input), input);
    }

    #[test]
    fn a_profile_outside_users_is_redacted_by_its_exact_path() {
        let profile = r"D:\Profiles\Alice";
        for (input, expected) in [
            (
                r"cache D:\Profiles\Alice\AppData\Local\victory",
                r"cache D:\Profiles\<user>\AppData\Local\victory",
            ),
            (r"d:/profiles/ALICE/x", r"d:/profiles/<user>/x"),
            (
                r#"{"path":"D:\\Profiles\\Alice\\file"}"#,
                r#"{"path":"D:\\Profiles\\<user>\\file"}"#,
            ),
            ("folder=D:\\Profiles\\Alice\r\nnext", "folder=D:\\Profiles\\<user>\r\nnext"),
        ] {
            assert_eq!(redact_profile(input, profile), expected);
        }
        // A longer name that only starts alike is not the profile's.
        assert_eq!(
            redact_profile(r"D:\Profiles\Alice2\x", profile),
            r"D:\Profiles\Alice2\x"
        );
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn decode_text_reads_utf16_and_utf8_marks() {
        assert_eq!(decode_text(&[0xFF, 0xFE, b'A', 0, b'B', 0]), "AB");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0, b'A', 0, b'B']), "AB");
        assert_eq!(decode_text(&[0xEF, 0xBB, 0xBF, b'h', b'i']), "hi");
        assert_eq!(decode_text(b"plain"), "plain");
        // An odd trailing byte ends in U+FFFD.
        assert_eq!(decode_text(&[0xFF, 0xFE, b'A', 0, b'B']), "A\u{FFFD}");
    }

    #[test]
    fn zip_sizes_beyond_the_32_bit_fields_are_refused() {
        assert!(validate_zip_sizes(&[("a.log", 10), ("b.log", 20)]).is_ok());
        let long = "x".repeat(usize::from(u16::MAX) + 1);
        assert!(validate_zip_sizes(&[(long.as_str(), 1)]).is_err());
        assert!(validate_zip_sizes(&[("big.log", usize::MAX)]).is_err());
    }

    #[test]
    fn a_stored_zip_round_trips_through_its_own_headers() {
        let dir = std::env::temp_dir().join(format!("victory-ziplogs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let entries = vec![
            ("logs/a.log".to_owned(), b"hello".to_vec()),
            ("summary.txt".to_owned(), b"second entry".to_vec()),
        ];
        let path = write_zip_unique(&dir, 42, &entries).unwrap();
        let bytes = fs::read(&path).unwrap();
        // Local header, then the stored data, then the central directory and EOCD.
        assert_eq!(&bytes[0..4], &0x0403_4B50u32.to_le_bytes());
        assert_eq!(&bytes[30..40], b"logs/a.log");
        assert_eq!(&bytes[40..45], b"hello");
        let eocd = &bytes[bytes.len() - 22..];
        assert_eq!(&eocd[0..4], &0x0605_4B50u32.to_le_bytes());
        assert_eq!(u16::from_le_bytes([eocd[8], eocd[9]]), 2);
        let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as usize;
        assert_eq!(&bytes[cd_offset..cd_offset + 4], &0x0201_4B50u32.to_le_bytes());
        // A second archive never replaces the first.
        let again = write_zip_unique(&dir, 42, &entries).unwrap();
        assert_ne!(path, again);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_data_logs_bundles_stalls_and_crashes_from_root_and_title_dir() {
        let dir = std::env::temp_dir().join(format!(
            "victory-ziplogs-stalls-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let title_dir = dir.join("7952987A");
        fs::create_dir_all(&title_dir).unwrap();
        fs::write(
            dir.join("stalls.log"),
            r"stall in C:\Users\Example\AppData\Local\victory",
        )
        .unwrap();
        fs::write(
            title_dir.join("stalls.log"),
            r"title stall in C:\Users\Example\data\7952987A",
        )
        .unwrap();
        fs::write(
            title_dir.join("crashes.log"),
            r"crash in C:\Users\Example\data\7952987A",
        )
        .unwrap();

        let mut entries = Vec::new();
        add_data_logs(&mut entries, &dir);

        let find = |name: &str| {
            entries
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
        };
        assert_eq!(
            find("logs/stalls.log").as_deref(),
            Some(r"stall in C:\Users\<user>\AppData\Local\victory")
        );
        assert_eq!(
            find("logs/7952987A-stalls.log").as_deref(),
            Some(r"title stall in C:\Users\<user>\data\7952987A")
        );
        assert_eq!(
            find("logs/crashes.log").as_deref(),
            Some(r"crash in C:\Users\<user>\data\7952987A")
        );

        // When only `<data_dir>\7952987A\stalls.log` exists, it is stored as `logs/stalls.log`.
        fs::remove_file(dir.join("stalls.log")).unwrap();
        let mut only_title = Vec::new();
        add_data_logs(&mut only_title, &dir);
        assert!(only_title.iter().any(|(n, _)| n == "logs/stalls.log"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundles_extra_config_files_play_log_and_pipeline_notes_with_size_cap() {
        let dir = std::env::temp_dir().join(format!(
            "victory-ziplogs-extras-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let pipe_dir = dir.join("cache").join("pipelines");
        fs::create_dir_all(&pipe_dir).unwrap();

        fs::write(dir.join("bindings.ini"), "A = Space\n").unwrap();
        fs::write(dir.join("controls.ini"), "mouse = 1\n").unwrap();
        fs::write(dir.join("live.toml"), "fov_3p_foot = 100\n").unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        let play_log = dir.join("custom-play.log");
        fs::write(&play_log, r"launch C:\Users\Alice\play.log").unwrap();
        fs::write(pipe_dir.join("drawn-pipelines.txt"), "pipe_hash_1\n").unwrap();
        // Oversized pipeline note (> 8 MiB) must be skipped.
        let oversized = vec![b'x'; (PIPELINE_NOTE_MAX as usize) + 1];
        fs::write(pipe_dir.join("quad-pipelines.txt"), oversized).unwrap();

        let mut entries = Vec::new();
        add_play_log(&mut entries, &play_log).unwrap();
        add_dir(&mut entries, &dir);
        add_pipeline_notes(&mut entries, &[pipe_dir]);

        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"launcher/play.log"), "{names:?}");
        assert!(names.contains(&"config/bindings.ini"), "{names:?}");
        assert!(names.contains(&"config/controls.ini"), "{names:?}");
        assert!(names.contains(&"config/live.toml"), "{names:?}");
        assert!(
            names.contains(&"cache/pipelines/drawn-pipelines.txt"),
            "{names:?}"
        );
        assert!(
            !names.contains(&"config/Cargo.toml"),
            "build files must never be bundled: {names:?}"
        );
        assert!(
            !names.contains(&"cache/pipelines/quad-pipelines.txt"),
            "pipeline notes > 8 MiB must be skipped: {names:?}"
        );

        let play_text = entries
            .iter()
            .find(|(n, _)| n == "launcher/play.log")
            .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
            .unwrap();
        assert_eq!(play_text, r"launch C:\Users\<user>\play.log");

        // Non-file --play-log returns an error.
        assert!(add_play_log(&mut entries, &dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
