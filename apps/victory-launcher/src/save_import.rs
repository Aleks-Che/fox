//! Atomic save-tree importer for VIctory (`<data_dir>\7952987A\saves`).
//!
//! Ported from VODKA v0.7.0 (`launcher/src-tauri/src/save_import.rs`,
//! `crates/larp-hle/src/modules/xgamesave/layout.rs`, and `pcsetup.rs:905-964`,
//! GPL-3.0-or-later) with zero extra workspace dependencies (uses a unique
//! sibling staging directory removed on `Drop` and a standalone read-only
//! layout validator matching `crates/victory-hle/src/modules/xgamesave/layout.rs`).
//!
//! Only the final two directory renames touch active saves; all container
//! validation runs on the staged copy BEFORE active saves are moved, and if
//! the second rename fails, the first rename is automatically rolled back so
//! existing saves are never lost.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Title directory name under `<data_dir>` containing `saves`.
pub const TITLE_ID: &str = "7952987A";

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Standalone read-only counterpart of `victory-hle`'s `xgamesave::layout`
/// (binary `manifest`, `blobs` count, FNV-1a container dir hash, legacy slots,
/// and Windows `FILE_ATTRIBUTE_REPARSE_POINT` / symlink rejection; `#886`).
mod save_layout {
    use std::fs;
    use std::io::{self, Error, ErrorKind};
    use std::path::{Path, PathBuf};

    pub const BLOB_COUNT: &str = "blobs";
    pub const MANIFEST: &str = "manifest";
    /// Readable part of a container's folder name, at most.
    const READABLE: usize = 100;
    /// Per user and title, as documented by `xgamesave`.
    pub const QUOTA: u64 = 256 << 20;

    /// `name` as a file name: letters, digits, `-` and `_` stay, every other
    /// byte becomes `%XX`. The result never contains a dot.
    pub fn file_name(name: &str) -> String {
        name.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    /// The name behind a file name from [`file_name`]; `None` for other files.
    pub fn decode(file: &str) -> Option<String> {
        if file.contains('.') {
            return None;
        }
        let mut out = Vec::new();
        let mut bytes = file.bytes();
        while let Some(b) = bytes.next() {
            if b == b'%' {
                let hex = [bytes.next()?, bytes.next()?];
                out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
            } else {
                out.push(b);
            }
        }
        String::from_utf8(out).ok()
    }

    /// Whether `meta` is a symlink or (on Windows) a reparse point (`0x400`, `#886`).
    pub fn linked(meta: &fs::Metadata) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return true;
            }
        }
        meta.is_symlink()
    }

    /// Only the reversible encoding emitted by the legacy writer denotes a save or blob.
    pub fn legacy_name(file: &str) -> Option<String> {
        let name = decode(file)?;
        file_name(&name).eq_ignore_ascii_case(file).then_some(name)
    }

    pub struct Legacy {
        #[allow(dead_code)]
        pub display: Option<String>,
        pub blobs: Vec<(String, PathBuf, u64)>,
    }

    /// Read-only structural checks for a legacy container folder.
    /// One malformed blob or unreadable `.display` invalidates the whole slot.
    pub fn legacy_contents(old: &Path) -> io::Result<Legacy> {
        let mut blobs = Vec::new();
        let mut budget = QUOTA;
        for entry in fs::read_dir(old)? {
            let entry = entry?;
            let Some(blob) = entry.file_name().to_str().and_then(legacy_name) else {
                continue;
            };
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_file() || linked(&meta) || meta.len() > budget {
                return Err(Error::new(ErrorKind::InvalidData, "invalid legacy blob"));
            }
            budget -= meta.len();
            blobs.push((blob, path, meta.len()));
        }
        blobs.sort_by(|a, b| a.0.cmp(&b.0));
        if blobs.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "duplicate legacy blob name",
            ));
        }
        let display_path = old.join(".display");
        let display = match fs::symlink_metadata(&display_path) {
            Ok(m) if m.is_file() && !linked(&m) => Some(fs::read_to_string(&display_path)?),
            Ok(_) => {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "invalid legacy display name",
                ));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Legacy { display, blobs })
    }

    /// The container's folder: its name made safe, cut short, then `~` and a
    /// 64-bit FNV-1a hash of the exact name (matching `xgamesave::layout`).
    pub fn container_dir(root: &Path, name: &str) -> PathBuf {
        let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        });
        let mut readable = file_name(name);
        readable.truncate(READABLE); // ASCII only
        root.join(format!("{readable}~{hash:016x}"))
    }

    /// Encodes a binary manifest (u32 LE length-prefixed UTF-8 strings:
    /// container name, display name, then each blob name).
    #[cfg(test)]
    pub fn manifest(name: &str, display: &str, blobs: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for s in [name, display].into_iter().chain(blobs.iter().copied()) {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out
    }

    pub struct Manifest {
        pub name: String,
        #[allow(dead_code)]
        pub display: String,
        pub blobs: Vec<String>,
        pub blob_sizes: Vec<u64>,
    }

    fn parse_manifest(bytes: &[u8]) -> Option<Manifest> {
        let mut out = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (len, tail) = rest.split_first_chunk::<4>()?;
            let len = u32::from_le_bytes(*len) as usize;
            out.push(String::from_utf8(tail.get(..len)?.to_vec()).ok()?);
            rest = &tail[len..];
        }
        let mut fields = out.into_iter();
        Some(Manifest {
            name: fields.next()?,
            display: fields.next()?,
            blobs: fields.collect(),
            blob_sizes: Vec::new(),
        })
    }

    pub fn version_number(name: &str) -> Option<u64> {
        let digits = name.strip_prefix('v')?;
        if digits.is_empty()
            || digits.starts_with('0')
            || !digits.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        digits.parse().ok()
    }

    // Discovery and validation must stop at linked/reparse records so a link
    // cannot masquerade as a valid save version.
    fn record_metadata(path: &Path) -> io::Result<fs::Metadata> {
        let meta = fs::symlink_metadata(path)?;
        if linked(&meta) {
            return Err(Error::new(ErrorKind::InvalidData, "linked save record"));
        }
        Ok(meta)
    }

    fn read_record(path: &Path) -> io::Result<Vec<u8>> {
        if !record_metadata(path)?.is_file() {
            return Err(Error::new(ErrorKind::InvalidData, "invalid save record"));
        }
        fs::read(path)
    }

    /// Validates a committed version folder: binary `manifest`, optional `blobs`
    /// count file, matching FNV-1a parent folder name, and every listed numbered
    /// blob file existing, non-empty, and non-reparse.
    pub fn complete_manifest(path: &Path) -> io::Result<Option<Manifest>> {
        if !record_metadata(path)?.is_dir() {
            return Ok(None);
        }
        let manifest = match read_record(&path.join(MANIFEST)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(mut names) = parse_manifest(&manifest) else {
            return Ok(None);
        };
        // New versions commit the blob count before the manifest (`#528`).
        match read_record(&path.join(BLOB_COUNT)) {
            Ok(count) if count == (names.blobs.len() as u32).to_le_bytes() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let expected = container_dir(Path::new(""), &names.name);
        let actual = path.parent().and_then(Path::file_name);
        if !actual
            .zip(expected.file_name())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return Ok(None);
        }
        names.blob_sizes.reserve_exact(names.blobs.len());
        let complete = (0..names.blobs.len()).try_fold(true, |ok, b| -> io::Result<bool> {
            match record_metadata(&path.join(b.to_string())) {
                Ok(m) => {
                    names.blob_sizes.push(m.len());
                    Ok(ok && m.is_file() && m.len() > 0)
                }
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        })?;
        Ok(complete.then_some(names))
    }
}

use save_layout::linked;

/// RAII sibling staging directory removed automatically on drop.
struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    fn create_in(parent: &Path) -> Result<Self, String> {
        let pid = std::process::id();
        for attempt in 0..32u64 {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!("saves-staging-{pid}-{nanos}-{seq}-{attempt}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "Не удалось создать временную папку {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }
        Err("Не удалось создать уникальную временную папку для импорта сохранений.".to_owned())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !linked(&m))
}

fn data_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !linked(&m) && m.len() > 0)
}

fn entries(dir: &Path) -> impl Iterator<Item = fs::DirEntry> {
    fs::read_dir(dir).into_iter().flatten().flatten()
}

fn modified_seconds(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// Read-only counterpart of `xgamesave::current`. A first write may have only a
/// staged version (`v1.new`). Once a version number is occupied, at least one
/// version must be complete and readable.
fn current_version(dir: &Path) -> io::Result<Option<(PathBuf, save_layout::Manifest)>> {
    let mut versions = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(n) = save_layout::version_number(&entry.file_name().to_string_lossy()) {
            versions.push((n, entry.path()));
        }
    }
    if versions.is_empty() {
        return Ok(None);
    }
    versions.sort_unstable_by_key(|(n, _)| std::cmp::Reverse(*n));
    for (_, path) in versions {
        // A torn version permits fallback; a read or linked-record error stops recovery.
        if let Some(manifest) = save_layout::complete_manifest(&path)? {
            return Ok(Some((path, manifest)));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "no complete committed save version",
    ))
}

/// Returns the valid readable timestamp (Unix seconds) of one `SARC*` story slot:
/// `manifest` mtime for versioned containers, or newest non-empty blob mtime for
/// non-superseded legacy containers.
fn story_date(slot: &fs::DirEntry) -> Option<u64> {
    let file = slot.file_name();
    let name = file.to_str()?;
    if !name.starts_with("SARC") || name.contains('.') || !plain_dir(&slot.path()) {
        return None;
    }
    if !name.contains('~') {
        let legacy = save_layout::legacy_name(name)?;
        let versioned = save_layout::container_dir(slot.path().parent()?, &legacy);
        if versioned.try_exists().ok()? {
            // Runtime migration defers to a committed slot and refuses to
            // overwrite a torn one. Do not count its stale predecessor.
            if !plain_dir(&versioned) {
                return None;
            }
            for child in fs::read_dir(&versioned).ok()? {
                if save_layout::version_number(child.ok()?.file_name().to_str()?).is_some() {
                    return None;
                }
            }
        }
        return save_layout::legacy_contents(&slot.path())
            .ok()?
            .blobs
            .into_iter()
            .filter(|(_, _, size)| *size > 0)
            .map(|(_, path, _)| modified_seconds(&path))
            .max();
    }

    let (path, manifest) = current_version(&slot.path()).ok()??;
    (!manifest.blobs.is_empty()
        && manifest.blob_sizes.iter().all(|&sz| sz > 0)
        && data_file(&path.join("0")))
    .then(|| modified_seconds(&path.join(save_layout::MANIFEST)))
}

/// Counts valid readable story save slots (`SARC*`) under `saves` and returns
/// `(slot_count, newest_readable_unix_secs)`.
pub fn story_slots(saves: &Path) -> (usize, u64) {
    let mut slots = 0;
    let mut newest = 0;
    if !plain_dir(saves) {
        return (0, 0);
    }
    for profile in entries(saves).filter(|e| plain_dir(&e.path())) {
        for title in entries(&profile.path()).filter(|e| plain_dir(&e.path())) {
            for time in entries(&title.path()).filter_map(|slot| story_date(&slot)) {
                slots += 1;
                newest = newest.max(time);
            }
        }
    }
    (slots, newest)
}

// Unlike best-effort discovery, a staged scan must not skip unreadable entries.
fn staged_dirs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn versioned_name(dir: &Path) -> Option<&str> {
    let (name, hash) = dir.file_name()?.to_str()?.rsplit_once('~')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

fn legacy_save_name(dir: &Path) -> Option<String> {
    let name = save_layout::legacy_name(dir.file_name()?.to_str()?)?;
    let slot = name
        .strip_prefix("SARC")
        .is_some_and(|digits| digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()));
    (name == "Player" || slot).then_some(name)
}

fn validate_legacy(title: &Path, dir: &Path, name: &str) -> io::Result<()> {
    if !plain_dir(dir) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let canonical = save_layout::container_dir(title, name);
    if canonical.try_exists()? && current_version(&canonical)?.is_some() {
        return Ok(());
    }
    save_layout::legacy_contents(dir).map(|_| ())
}

/// Validates every versioned and legacy save container under `saves` (`#886`).
/// Returns a Russian error listing every broken/unreadable container name when
/// any container is corrupt, torn without a fallback, or blocked by a file.
pub fn validate_staged_saves(saves: &Path) -> Result<(), String> {
    let mut unusable = Vec::new();
    let profiles =
        staged_dirs(saves).map_err(|e| format!("Не удалось прочитать папку сохранений: {e}"))?;
    for profile in profiles {
        let titles = staged_dirs(&profile)
            .map_err(|e| format!("Не удалось прочитать профиль {}: {e}", profile.display()))?;
        for title in titles {
            let rd = fs::read_dir(&title)
                .map_err(|e| format!("Не удалось прочитать {}: {e}", title.display()))?;
            for entry in rd {
                let entry = entry.map_err(|e| format!("Ошибка чтения контейнера: {e}"))?;
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .map_err(|e| format!("Ошибка чтения типа {}: {e}", path.display()))?;
                if let Some(prefix) = versioned_name(&path) {
                    let name =
                        save_layout::legacy_name(prefix).unwrap_or_else(|| prefix.to_owned());
                    let blocked = if file_type.is_dir() {
                        current_version(&path).is_err()
                    } else {
                        save_layout::container_dir(&title, &name)
                            .as_os_str()
                            .eq_ignore_ascii_case(path.as_os_str())
                    };
                    if blocked {
                        unusable.push(name);
                    }
                } else if let Some(name) = legacy_save_name(&path)
                    && validate_legacy(&title, &path, &name).is_err()
                {
                    unusable.push(name);
                }
            }
        }
    }
    unusable.sort_unstable();
    unusable.dedup();
    if !unusable.is_empty() {
        return Err(format!(
            "Повреждённые или нечитаемые контейнеры сохранений: {}. Выберите другую резервную копию.",
            unusable.join(", ")
        ));
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<u64, String> {
    // A mapped drive and its UNC path need not canonicalize identically. Never
    // descend into our own randomly named staging folder through an alias.
    let staging_name = to.parent().and_then(Path::file_name);
    let mut pending = vec![(from.to_owned(), to.to_owned())];
    let mut copied = 0u64;
    while let Some((dir, dest)) = pending.pop() {
        fs::create_dir(&dest)
            .map_err(|e| format!("Не удалось создать папку {}: {e}", dest.display()))?;
        let rd = fs::read_dir(&dir)
            .map_err(|e| format!("Не удалось прочитать папку {}: {e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("Ошибка чтения каталога: {e}"))?;
            let target = dest.join(entry.file_name());
            // `DirEntry::metadata` does not follow symlinks.
            let metadata = entry
                .metadata()
                .map_err(|e| format!("Не удалось прочитать метаданные {}: {e}", entry.path().display()))?;
            if linked(&metadata) || !(metadata.is_file() || metadata.is_dir()) {
                return Err(format!(
                    "Выберите обычную папку сохранений без ссылок, junction и спецфайлов. Обнаружен: {}",
                    entry.path().display()
                ));
            }
            if metadata.is_dir() {
                if Some(entry.file_name().as_os_str()) == staging_name {
                    return Err(
                        "Выберите папку сохранений, отдельную от текущих сохранений VIctory."
                            .to_owned(),
                    );
                }
                pending.push((entry.path(), target));
            } else {
                fs::copy(entry.path(), &target).map_err(|e| {
                    format!("Копирование файла {}: {e}", entry.path().display())
                })?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

/// Resolves a user-picked folder (which might be `<data>`, `<root>` containing
/// `data\7952987A\saves`, or `<data>\7952987A`) to the `<data>` folder holding
/// `7952987A\saves`.
pub fn resolve_picked_data_dir(picked: &Path) -> PathBuf {
    if plain_dir(&picked.join(TITLE_ID).join("saves")) {
        return picked.to_path_buf();
    }
    if plain_dir(&picked.join("data").join(TITLE_ID).join("saves")) {
        return picked.join("data");
    }
    if picked
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(TITLE_ID))
        && plain_dir(&picked.join("saves"))
        && let Some(parent) = picked.parent()
    {
        return parent.to_path_buf();
    }
    picked.to_path_buf()
}

/// Ranks candidate `<data>` folders by newest readable valid `manifest` / legacy
/// blob modification time (skipping `current_data_dir`, unreadable trees, and
/// folders with corrupt containers).
pub fn suggest_import_dir_from(
    candidates: &[PathBuf],
    current_data_dir: &Path,
) -> Option<(PathBuf, usize)> {
    let current_canon = fs::canonicalize(current_data_dir)
        .unwrap_or_else(|_| current_data_dir.to_path_buf());
    let mut best: Option<(PathBuf, usize, u64)> = None;
    for dir in candidates {
        let saves = dir.join(TITLE_ID).join("saves");
        if !plain_dir(&saves) {
            continue;
        }
        let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        if canon == current_canon {
            continue;
        }
        if validate_staged_saves(&saves).is_err() {
            continue;
        }
        let (slots, newest) = story_slots(&saves);
        if slots > 0
            && best
                .as_ref()
                .is_none_or(|b| (newest, slots) > (b.2, b.1))
        {
            best = Some((dir.clone(), slots, newest));
        }
    }
    best.map(|(dir, slots, _)| (dir, slots))
}

/// Discovers an existing external save folder (`%LOCALAPPDATA%\larp\data` or
/// `%LOCALAPPDATA%\vodka\data`) with at least one valid story slot, excluding
/// `current_data_dir`, ranked by newest readable valid save timestamp.
pub fn suggest_import_dir(current_data_dir: &Path) -> Option<(PathBuf, usize)> {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    let candidates = [
        local.join("larp").join("data"),
        local.join("vodka").join("data"),
    ];
    suggest_import_dir_from(&candidates, current_data_dir)
}

/// Atomically imports saves from `source_data_dir\7952987A\saves` into
/// `dest_data_dir\7952987A\saves`, validating all containers before moving
/// active saves, backing up any existing saves to `saves-backup-<timestamp>`,
/// and rolling back on error.
pub fn import_saves(source_data_dir: &Path, dest_data_dir: &Path) -> Result<String, String> {
    let saves = source_data_dir.join(TITLE_ID).join("saves");
    if !plain_dir(&saves) {
        return Err(format!(
            "В выбранной папке не найдена обычная директория сохранений {TITLE_ID}\\saves: {}",
            source_data_dir.display()
        ));
    }
    let from = fs::canonicalize(&saves)
        .map_err(|e| format!("Не удалось разрешить путь {}: {e}", saves.display()))?;
    let title = dest_data_dir.join(TITLE_ID);
    let to = title.join("saves");

    // Check the nearest existing ancestor before creating directories that
    // could end up inside the source. Resolve aliases in either direction.
    let parent = title
        .ancestors()
        .find(|p| p.exists())
        .ok_or_else(|| "Недоступен целевой диск для сохранений.".to_owned())?;
    let parent_canon = fs::canonicalize(parent)
        .map_err(|e| format!("Не удалось разрешить путь {}: {e}", parent.display()))?;
    let to_exists = to
        .try_exists()
        .map_err(|e| format!("Не удалось проверить {}: {e}", to.display()))?;
    let overlap = parent_canon.starts_with(&from)
        || (to_exists
            && from.starts_with(
                fs::canonicalize(&to)
                    .map_err(|e| format!("Не удалось разрешить {}: {e}", to.display()))?,
            ));
    if overlap {
        return Err(
            "Выберите папку сохранений, отдельную от текущих сохранений VIctory.".to_owned(),
        );
    }

    fs::create_dir_all(&title)
        .map_err(|e| format!("Не удалось создать папку {}: {e}", title.display()))?;
    let staging = StagingDir::create_in(&title)?;
    let staged = staging.path().join("saves");
    let copied = copy_tree(&from, &staged)?;
    // Reject corrupt or unreadable containers BEFORE moving/overwriting active saves (#886).
    validate_staged_saves(&staged)?;
    let (slots, _) = story_slots(&staged);
    if slots == 0 {
        return Err(format!(
            "В папке {} не найдено сюжетных сохранений (SARC*).",
            source_data_dir.display()
        ));
    }

    let backup = install_staged_saves(&staged, &title)?;
    let note = backup.map_or_else(String::new, |path| {
        format!(
            "\n\nПредыдущие сохранения VIctory сохранены в резервную копию:\n{}",
            path.display()
        )
    });
    Ok(format!(
        "Импортировано {copied} файлов ({slots} слот(а/ов) сохранений).{note}"
    ))
}

fn install_staged_saves(staged: &Path, title: &Path) -> Result<Option<PathBuf>, String> {
    let to = title.join("saves");
    let backup = match fs::symlink_metadata(&to) {
        Ok(metadata) => {
            if !metadata.is_dir() || linked(&metadata) {
                return Err(format!(
                    "Невозможно заменить {}: текущие сохранения должны быть обычной папкой.",
                    to.display()
                ));
            }
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let backup = title.join(format!("saves-backup-{stamp}"));
            if backup
                .try_exists()
                .map_err(|e| format!("Ошибка проверки резервной копии: {e}"))?
            {
                return Err(
                    "Папка резервной копии уже существует. Повторите импорт.".to_owned(),
                );
            }
            fs::rename(&to, &backup)
                .map_err(|e| format!("Создание резервной копии {}: {e}", to.display()))?;
            Some(backup)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!("Проверка текущих сохранений: {e}"));
        }
    };
    install_or_restore(staged, &to, backup.as_deref())?;
    Ok(backup)
}

fn install_or_restore(staged: &Path, to: &Path, backup: Option<&Path>) -> Result<(), String> {
    if let Err(error) = fs::rename(staged, to) {
        if let Some(backup) = backup
            && let Err(rb_err) = fs::rename(backup, to)
        {
            return Err(format!(
                "Импорт не удался ({error}), и откат не выполнен ({rb_err}). Восстановите предыдущие сохранения вручную из {}",
                backup.display()
            ));
        }
        return Err(format!("Установка импортированных сохранений: {error}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY: &str = "saves/profile/game/SARC0001/save";

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "victory-saveimport-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn write_version(game: &Path, name: &str, version: &str, blobs: &[&str]) -> PathBuf {
        let dir = save_layout::container_dir(game, name).join(version);
        write(
            &dir.join(save_layout::MANIFEST),
            &save_layout::manifest(name, "", blobs),
        );
        write(
            &dir.join(save_layout::BLOB_COUNT),
            &(blobs.len() as u32).to_le_bytes(),
        );
        for (i, blob) in blobs.iter().enumerate() {
            write(&dir.join(i.to_string()), blob.as_bytes());
        }
        dir
    }

    fn assert_unchanged(title: &Path) {
        assert_eq!(fs::read(title.join(LEGACY)).unwrap(), b"original");
        // No displaced saves, backups, or abandoned staging directories.
        assert_eq!(fs::read_dir(title).unwrap().count(), 1);
    }

    #[test]
    fn only_live_story_slots_are_discovered_and_imported() {
        let temp = TempRoot::new("live");
        let source = temp.path().join("source");
        let saves = source.join(TITLE_ID).join("saves");
        let game = saves.join("profile/game");
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        write(&title.join(LEGACY), b"original");

        write(&game.join("SARC0001/.display"), b"slot");
        write(&game.join("SARC0001/save"), b"");
        write(&game.join("settings"), b"unrelated");
        write(&game.join("SARC0002~x/v1/0"), b"no manifest");
        write(&game.join("SARC0003~x/v1/manifest"), b"no blob");
        for version in ["SARC0004~x.gone/v1", "SARC0005~x/v1.new", "SARC0006~x/v01"] {
            write(&game.join(version).join("0"), b"unused");
            write(&game.join(version).join("manifest"), b"unused");
        }
        assert_eq!(story_slots(&saves).0, 0);
        assert!(import_saves(&source, &current).is_err());
        assert_unchanged(&title);

        write(&game.join("SARC0001/save"), b"legacy");
        assert_eq!(story_slots(&saves).0, 1);
        import_saves(&source, &current).unwrap();
        assert_eq!(fs::read(title.join(LEGACY)).unwrap(), b"legacy");
        assert_eq!(
            fs::read(source.join(TITLE_ID).join(LEGACY)).unwrap(),
            b"legacy"
        );
    }

    #[test]
    fn versioned_xgamesave_slot_is_accepted_and_validates_binary_manifest() {
        let temp = TempRoot::new("versioned");
        let source = temp.path().join("source");
        let game = source
            .join(TITLE_ID)
            .join("saves")
            .join("0009000000000001")
            .join("t");
        write_version(&game, "SARC0001", "v1", &["story"]);

        let current = temp.path().join("current");
        let msg = import_saves(&source, &current).unwrap();
        assert!(msg.contains("3 файлов"), "{msg}");
        let expected_blob = save_layout::container_dir(
            &current
                .join(TITLE_ID)
                .join("saves/0009000000000001/t"),
            "SARC0001",
        )
        .join("v1/0");
        assert!(expected_blob.is_file());
    }

    #[test]
    fn corrupt_containers_are_rejected_with_exact_russian_names_before_moving_saves() {
        let temp = TempRoot::new("corrupt-siblings");
        let source = temp.path().join("source");
        let saves = source.join(TITLE_ID).join("saves");
        let game = saves.join("0009000000000001/default");
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        write(&title.join(LEGACY), b"original");

        // Good story sibling + torn Player + missing numbered blob in SARC0000 + mismatched blobs count in SARC0002.
        write_version(&game, "SARC0001", "v1", &["story"]);
        let player = write_version(&game, "Player", "v2", &["settings"]);
        write(&player.join(save_layout::MANIFEST), b"torn");
        let slot0 = write_version(&game, "SARC0000", "v1", &["story", "extra"]);
        fs::remove_file(slot0.join("1")).unwrap();
        let slot2 = write_version(&game, "SARC0002", "v1", &["story"]);
        write(&slot2.join(save_layout::BLOB_COUNT), &99u32.to_le_bytes());

        let err = import_saves(&source, &current).unwrap_err();
        assert!(
            err.contains("Повреждённые или нечитаемые контейнеры сохранений: Player, SARC0000, SARC0002."),
            "{err}"
        );
        assert_unchanged(&title);

        // Empty (0-byte) numbered blob also invalidates the container.
        let temp2 = TempRoot::new("empty-blob");
        let src2 = temp2.path().join("source");
        let g2 = src2.join(TITLE_ID).join("saves/p/t");
        let cur2 = temp2.path().join("current");
        write(&cur2.join(TITLE_ID).join(LEGACY), b"original");
        write_version(&g2, "SARC0001", "v1", &["story"]);
        let empty_slot = write_version(&g2, "SARC0003", "v1", &["story"]);
        write(&empty_slot.join("0"), b"");
        let err2 = import_saves(&src2, &cur2).unwrap_err();
        assert!(err2.contains("SARC0003"), "{err2}");
        assert_unchanged(&cur2.join(TITLE_ID));
    }

    #[test]
    fn broken_legacy_containers_and_blocking_files_reject_import_until_superseded() {
        let temp = TempRoot::new("legacy-validate");
        let source = temp.path().join("source");
        let saves = source.join(TITLE_ID).join("saves");
        let game = saves.join("profile/title");
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        write(&title.join(LEGACY), b"original");

        write_version(&game, "SARC0001", "v1", &["story"]);
        write(&game.join("Player/settings"), b"legacy");
        write(&game.join("Player/.display"), b"\xff");
        let err = import_saves(&source, &current).unwrap_err();
        assert!(err.contains("Player"), "{err}");
        assert_unchanged(&title);

        // Once superseded by a valid committed versioned container, import succeeds.
        write_version(&game, "Player", "v1", &["settings"]);
        import_saves(&source, &current).unwrap();

        // A file blocking a canonical container path rejects the whole import.
        let temp2 = TempRoot::new("blocking-file");
        let src2 = temp2.path().join("source");
        let g2 = src2.join(TITLE_ID).join("saves/profile/title");
        let cur2 = temp2.path().join("current");
        write(&cur2.join(TITLE_ID).join(LEGACY), b"original");
        write_version(&g2, "SARC0001", "v1", &["story"]);
        write(&g2.join("Player"), b"conflict");
        let err2 = import_saves(&src2, &cur2).unwrap_err();
        assert!(err2.contains("Player"), "{err2}");
        assert_unchanged(&cur2.join(TITLE_ID));
    }

    #[test]
    fn torn_newer_version_falls_back_while_unreadable_manifest_dir_stops_recovery() {
        let temp = TempRoot::new("fallback");
        let source = temp.path().join("source");
        let game = source.join(TITLE_ID).join("saves/profile/title");
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        write(&title.join(LEGACY), b"original");

        write_version(&game, "SARC0001", "v1", &["story"]);
        write_version(&game, "Player", "v9", &["settings"]);
        let bad_dir = save_layout::container_dir(&game, "Player").join("v10/manifest");
        fs::create_dir_all(&bad_dir).unwrap();
        let err = import_saves(&source, &current).unwrap_err();
        assert!(err.contains("Player"), "{err}");
        assert_unchanged(&title);

        // Replacing unreadable dir with torn bytes lets v9 serve as valid fallback.
        fs::remove_dir(&bad_dir).unwrap();
        write(&bad_dir, b"torn");
        import_saves(&source, &current).unwrap();
    }

    #[test]
    fn suggest_import_dir_ranks_by_newest_readable_valid_save_and_skips_corrupt() {
        let temp = TempRoot::new("suggest-rank");
        let current = temp.path().join("current");
        fs::create_dir_all(&current).unwrap();

        let older = temp.path().join("older");
        let older_game = older.join(TITLE_ID).join("saves/p/t");
        write_version(&older_game, "SARC0001", "v1", &["old"]);

        // Ensure a distinct mtime second on Windows filesystems.
        std::thread::sleep(std::time::Duration::from_millis(1100));

        let newer = temp.path().join("newer");
        let newer_game = newer.join(TITLE_ID).join("saves/p/t");
        write_version(&newer_game, "SARC0001", "v1", &["new"]);

        std::thread::sleep(std::time::Duration::from_millis(1100));

        // Corrupt candidate is even newer, but must be skipped!
        let corrupt = temp.path().join("corrupt");
        let corrupt_game = corrupt.join(TITLE_ID).join("saves/p/t");
        write_version(&corrupt_game, "SARC0001", "v1", &["newer-but-bad-sibling"]);
        let bad_player = write_version(&corrupt_game, "Player", "v1", &["x"]);
        write(&bad_player.join(save_layout::MANIFEST), b"broken");

        let candidates = vec![older.clone(), newer.clone(), corrupt];
        let picked = suggest_import_dir_from(&candidates, &current).unwrap();
        assert_eq!(picked, (newer, 1));
    }

    #[test]
    fn repeated_imports_keep_each_previous_tree() {
        let temp = TempRoot::new("repeat");
        let source = temp.path().join("source");
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        for data in [b"first", b"other", b"final"] {
            write(&source.join(TITLE_ID).join(LEGACY), data);
            // Brief spacing so nanosecond backup timestamps stay distinct.
            std::thread::sleep(std::time::Duration::from_millis(2));
            let message = import_saves(&source, &current).unwrap();
            assert_eq!(message.contains("saves-backup-"), data != b"first");
            assert_eq!(fs::read(title.join(LEGACY)).unwrap(), data);
        }

        let mut backups: Vec<_> = fs::read_dir(&title)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p != &title.join("saves"))
            .map(|p| fs::read(p.join("profile/game/SARC0001/save")).unwrap())
            .collect();
        backups.sort();
        assert_eq!(backups, [b"first".to_vec(), b"other".to_vec()]);
    }

    #[test]
    fn empty_or_overlapping_sources_leave_active_saves_in_place() {
        let temp = TempRoot::new("overlap");
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        let saves = title.join("saves");
        write(&title.join(LEGACY), b"original");
        let empty = temp.path().join("empty");
        fs::create_dir_all(empty.join(TITLE_ID).join("saves")).unwrap();
        for source in [&empty, &current] {
            assert!(import_saves(source, &current).is_err());
            assert_unchanged(&title);
        }

        let nested = saves.join("nested");
        assert!(import_saves(&current, &nested).is_err());
        assert!(!nested.exists());
        write(&nested.join(TITLE_ID).join(LEGACY), b"nested");
        assert!(import_saves(&nested, &current).is_err());
        assert_unchanged(&title);
    }

    #[test]
    fn failed_install_restores_the_backup() {
        let temp = TempRoot::new("rollback");
        let title = temp.path();
        write(&title.join(LEGACY), b"original");
        let error = install_staged_saves(&title.join("missing"), title).unwrap_err();
        assert!(error.contains("Установка импортированных сохранений"), "{error}");
        assert_unchanged(title);
    }

    #[test]
    fn failed_rollback_keeps_and_identifies_the_backup() {
        let temp = TempRoot::new("rollback-fail");
        let title = temp.path();
        let backup = title.join("saves-backup-test");
        let active = title.join("saves");
        write(&backup.join("old"), b"original");
        write(&active.join("new"), b"other");
        let error =
            install_or_restore(&title.join("missing"), &active, Some(&backup)).unwrap_err();
        assert!(error.contains(&backup.display().to_string()), "{error}");
        assert_eq!(fs::read(backup.join("old")).unwrap(), b"original");
        assert_eq!(fs::read(active.join("new")).unwrap(), b"other");
    }

    #[cfg(windows)]
    #[test]
    fn locked_source_file_does_not_displace_current_saves() {
        use std::os::windows::fs::OpenOptionsExt;

        let temp = TempRoot::new("locked");
        let source = temp.path().join("source");
        let slot = source.join(TITLE_ID).join(LEGACY);
        write(&slot, b"valid");
        let _lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&slot)
            .unwrap();
        let current = temp.path().join("current");
        let title = current.join(TITLE_ID);
        write(&title.join(LEGACY), b"original");
        let error = import_saves(&source, &current).unwrap_err();
        assert!(error.contains("Копирование файла"), "{error}");
        assert_unchanged(&title);
    }

    #[test]
    fn resolve_picked_data_dir_handles_root_data_and_title_folders() {
        let temp = TempRoot::new("resolve");
        let data = temp.path().join("data");
        fs::create_dir_all(data.join(TITLE_ID).join("saves")).unwrap();
        assert_eq!(resolve_picked_data_dir(temp.path()), data);
        assert_eq!(resolve_picked_data_dir(&data), data);
        assert_eq!(resolve_picked_data_dir(&data.join(TITLE_ID)), data);
    }
}
