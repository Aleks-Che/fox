//! Atomic save-tree importer for VIctory (`<data_dir>\7952987A\saves`).
//!
//! Ported from VODKA (`launcher/src-tauri/src/save_import.rs` &
//! `pcsetup.rs:905-964`, GPL-3.0-or-later) with zero extra dependencies
//! (uses a unique sibling staging directory removed on `Drop`).
//!
//! Only the final two directory renames touch active saves; if the second
//! rename fails, the first rename is automatically rolled back so existing
//! saves are never lost.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Title directory name under `<data_dir>` containing `saves`.
pub const TITLE_ID: &str = "7952987A";

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Directory junctions report `is_dir() == true` too; reject all reparse points.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_symlink()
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

/// Recognizes both legacy `SARC*` blobs and versioned `SARC*~*/v<N>/{manifest, 0}`
/// story save layouts written by `xgamesave`.
fn has_story_data(slot: &fs::DirEntry) -> bool {
    let name = slot.file_name();
    let name = name.to_string_lossy();
    if !name.starts_with("SARC") || name.contains('.') || !plain_dir(&slot.path()) {
        return false;
    }
    entries(&slot.path()).any(|entry| {
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if !name.contains('~') {
            return !file.contains('.') && data_file(&entry.path());
        }
        file.strip_prefix('v').is_some_and(|n| {
            !n.starts_with('0')
                && n.bytes().all(|c| c.is_ascii_digit())
                && n.parse::<u64>().is_ok()
        }) && plain_dir(&entry.path())
            && data_file(&entry.path().join("manifest"))
            && data_file(&entry.path().join("0"))
    })
}

/// Counts valid story save slots (`SARC*`) under `saves` and returns
/// `(slot_count, newest_unix_secs)`.
pub fn story_slots(saves: &Path) -> (usize, u64) {
    let mut slots = 0;
    let mut newest = 0;
    if !plain_dir(saves) {
        return (0, 0);
    }
    for profile in entries(saves).filter(|e| plain_dir(&e.path())) {
        for title in entries(&profile.path()).filter(|e| plain_dir(&e.path())) {
            for slot in entries(&title.path()).filter(has_story_data) {
                slots += 1;
                let time = slot
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                newest = newest.max(time);
            }
        }
    }
    (slots, newest)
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

/// Discovers an existing external save folder (`%LOCALAPPDATA%\larp\data` or
/// `%LOCALAPPDATA%\vodka\data`) with at least one valid story slot, excluding
/// `current_data_dir`, to pre-seed the Win32 folder picker.
pub fn suggest_import_dir(current_data_dir: &Path) -> Option<(PathBuf, usize)> {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    let candidates = [
        local.join("larp").join("data"),
        local.join("vodka").join("data"),
    ];
    let current_canon = fs::canonicalize(current_data_dir)
        .unwrap_or_else(|_| current_data_dir.to_path_buf());
    let mut best: Option<(PathBuf, usize, u64)> = None;
    for dir in candidates {
        let saves = dir.join(TITLE_ID).join("saves");
        if !plain_dir(&saves) {
            continue;
        }
        let canon = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if canon == current_canon {
            continue;
        }
        let (slots, newest) = story_slots(&saves);
        if slots > 0 && best.as_ref().is_none_or(|b| newest > b.2) {
            best = Some((dir, slots, newest));
        }
    }
    best.map(|(dir, slots, _)| (dir, slots))
}

/// Atomically imports saves from `source_data_dir\7952987A\saves` into
/// `dest_data_dir\7952987A\saves`, backing up any existing saves to
/// `saves-backup-<timestamp>` and rolling back on error.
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
    fn versioned_xgamesave_slot_is_accepted() {
        let temp = TempRoot::new("versioned");
        let source = temp.path().join("source");
        let slot = source
            .join(TITLE_ID)
            .join("saves")
            .join("0009000000000001")
            .join("t")
            .join("SARC0001~x")
            .join("v1");
        write(&slot.join("0"), b"save-data");
        write(&slot.join("manifest"), b"manifest-data");

        let current = temp.path().join("current");
        let msg = import_saves(&source, &current).unwrap();
        assert!(msg.contains("2 файлов"), "{msg}");
        assert!(current
            .join(TITLE_ID)
            .join("saves/0009000000000001/t/SARC0001~x/v1/0")
            .is_file());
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
