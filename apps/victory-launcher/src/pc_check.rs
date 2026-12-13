//! Pure-Win32 pre-launch PC checks & one-click health diagnostics.
//!
//! Pure-Rust pagefile/driver/game-file parsing logic ported from VODKA
//! (`launcher/src-tauri/src/pcsetup.rs`, GPL-3.0-or-later). All OS queries use
//! direct Win32 APIs (`RegGetValueW`, `GetDiskFreeSpaceExW`,
//! `GlobalMemoryStatusEx`, `CreateToolhelp32Snapshot`, DXGI) — zero child
//! spawns of `reg.exe`, `tasklist.exe`, or `powershell.exe`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::config::{LauncherConfig, find_victory_exe, hags_enabled};
use crate::runner::{self, NvProfileCheck};

const GAME_EXE: &str = "game_scarlett_master.exe";
const MIN_NVIDIA_DRIVER: (u32, u32) = (572, 16);

/// Critical files in the game folder whose absence causes immediate assertions.
const GAME_FILES: &[(&str, &str)] = &[
    ("appdata0.rpf", "appdata0.rpf (рядом с game_scarlett_master.exe)"),
    (
        r"data\ttdb\graphics\ttdb_graphics.ttpf",
        r"data\ttdb\graphics\ttdb_graphics.ttpf",
    ),
];

/// Controller remappers that can double or swap buttons when running alongside
/// VIctory's native gamepad input.
const REMAPPERS: &[(&str, &str)] = &[
    ("ds4windows.exe", "DS4Windows"),
    ("dsx.exe", "DSX"),
    ("rewasd.exe", "reWASD"),
    ("rewasdengine.exe", "reWASD"),
    ("x360ce.exe", "x360ce"),
    ("joytokey.exe", "JoyToKey"),
    ("antimicrox.exe", "AntiMicroX"),
];

/// Overlays known to conflict with D3D12 Frame Generation / present hooks.
const OVERLAYS: &[(&str, &str)] = &[
    ("rtss.exe", "RivaTuner Statistics Server"),
    ("msiafterburner.exe", "MSI Afterburner"),
];

/// Severity of one diagnostic item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckStatus {
    Ok,
    Info,
    Warn,
    Bad,
}

impl CheckStatus {
    fn tag(self) -> &'static str {
        match self {
            Self::Ok => "[OK]",
            Self::Info => "[i]",
            Self::Warn => "[!]",
            Self::Bad => "[X]",
        }
    }
}

/// One line in the "Проверить ПК" report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckItem {
    pub title: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

/// Complete PC health summary for the Win32 modal report.
#[derive(Clone, Debug)]
pub struct PcHealthReport {
    pub items: Vec<CheckItem>,
    pub worst: CheckStatus,
}

impl PcHealthReport {
    pub fn format_text(&self) -> String {
        let mut out = String::new();
        for item in &self.items {
            out.push_str(&format!(
                "{} {}: {}\n",
                item.status.tag(),
                item.title,
                item.detail
            ));
        }
        out
    }

    pub fn status_summary(&self) -> String {
        let bad = self.items.iter().filter(|i| i.status == CheckStatus::Bad).count();
        let warn = self.items.iter().filter(|i| i.status == CheckStatus::Warn).count();
        if bad == 0 && warn == 0 {
            "Проверка ПК: все проверки пройдены (OK).".to_owned()
        } else {
            format!("Проверка ПК: критических проблем {bad}, предупреждений {warn}.")
        }
    }
}

/// Hardware facts gathered via DXGI and `GlobalMemoryStatusEx`.
#[derive(Clone, Debug, Default)]
pub struct HardwareFacts {
    pub gpu_name: String,
    pub vendor_id: u32,
    pub vram_gb: f64,
    pub nvidia_driver: Option<(u32, u32)>,
    pub adapter_count: usize,
    pub ram_gb: f64,
}

/// Recommended NVIDIA shader heap size in MiB for the detected VRAM:
/// `1024 MiB` for `<= 10 GB` VRAM, `2048 MiB` for `>= 12 GB` VRAM.
pub fn recommended_nv_heap_mb(vram_gb: f64) -> u32 {
    if vram_gb >= 11.5 { 2048 } else { 1024 }
}

/// Decodes NVIDIA's version `(major, minor)` from the DXGI UMD version
/// `a.b.c.d` (e.g. `32.0.15.7216` -> `(572, 16)`).
pub fn nvidia_version(umd: u64) -> (u32, u32) {
    let c = ((umd >> 16) & 0xffff) as u32;
    let d = (umd & 0xffff) as u32;
    let joined = (c % 10) * 10000 + d;
    (joined / 100, joined % 100)
}

/// Configured Windows pagefile mode from `PagingFiles`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pagefile {
    None,
    /// System managed on at least one drive.
    Managed,
    /// Combined configured maximum of distinct fixed pagefiles in MiB.
    Custom(u64),
}

/// Pre-launch assessment of the Windows pagefile and free space.
#[derive(Clone, Debug, PartialEq)]
pub enum PagefileAssessment {
    Ok(String),
    WarnLowFreeSpace { drive: String, free_gb: f64 },
    WarnTooSmall {
        max_mb: u64,
        commit_mb: u64,
        wanted_mb: u64,
    },
    WarnDisabled,
    Unknown,
}

impl PagefileAssessment {
    pub fn prelaunch_warning(&self) -> Option<String> {
        match self {
            Self::Ok(_) | Self::Unknown => None,
            Self::WarnDisabled => Some(
                "Файл подкачки Windows отключён!\n\n\
                 GTA VI и компилятор шейдеров требуют файл подкачки: без него весьма вероятны вылеты \
                 с ошибками «os error 1455» и «0xC0000409».\n\n\
                 Рекомендуется включить «Размер по выбору системы» в параметрах быстродействия Windows и перезагрузить ПК.\n\n\
                 Всё равно запустить игру сейчас?"
                    .to_owned(),
            ),
            Self::WarnTooSmall {
                max_mb,
                commit_mb,
                wanted_mb,
            } => Some(format!(
                "Фиксированный файл подкачки Windows слишком мал: макс. {} ГБ (общий лимит памяти ~{} ГБ; рекомендуется не менее {} ГБ файла подкачки).\n\n\
                 При нехватке виртуальной памяти игра и компилятор шейдеров могут вылетать с «os error 1455» / «0xC0000409».\n\
                 Рекомендуется установить режим «Размер по выбору системы».\n\n\
                 Всё равно запустить игру сейчас?",
                max_mb / 1024,
                commit_mb / 1024,
                wanted_mb.div_ceil(1024)
            )),
            Self::WarnLowFreeSpace { drive, free_gb } => Some(format!(
                "Файл подкачки управляется системой, но на диске {drive} свободно всего {free_gb:.1} ГБ (нужно не менее 20 ГБ).\n\n\
                 Если Windows не сможет расширить файл подкачки, возможен вылет «os error 1455».\n\n\
                 Всё равно запустить игру сейчас?"
            )),
        }
    }
}

/// Parses a single `PagingFiles` entry from the right so spaces in paths are
/// preserved; returns `None` for system-managed entries (`?:\pagefile.sys` or `0 0`).
pub fn fixed_pagefile(entry: &str) -> Option<(&str, u64)> {
    let entry = entry.trim_start_matches(r"\??\");
    if entry.starts_with('?') {
        return None;
    }
    let (prefix, maximum) = entry.rsplit_once(char::is_whitespace)?;
    let maximum = maximum.parse::<u64>().ok()?;
    let prefix = prefix.trim_end();
    let (path, initial) = prefix
        .rsplit_once(char::is_whitespace)
        .and_then(|(path, size)| size.parse::<u64>().ok().map(|n| (path.trim_end(), n)))
        .unwrap_or((prefix, 0));
    (initial != 0 || maximum != 0).then_some((path, maximum))
}

/// Splits either native NUL-delimited or `reg.exe`-style `\0`-delimited
/// multi-string entries.
fn split_multi_entries(data: &str) -> impl Iterator<Item = &str> {
    data.split('\0')
        .flat_map(|part| part.split("\\0"))
        .map(str::trim)
        .filter(|e| !e.is_empty())
}

/// Parses `PagingFiles` entries into [`Pagefile`], deduplicating distinct paths
/// case-insensitively and saturating the combined maximum.
pub fn parse_pagefile(data: &str) -> Pagefile {
    let mut limits: BTreeMap<String, u64> = BTreeMap::new();
    for entry in split_multi_entries(data) {
        let Some((path, maximum)) = fixed_pagefile(entry) else {
            return Pagefile::Managed;
        };
        let limit = limits.entry(path.to_ascii_lowercase()).or_insert(0);
        *limit = maximum.max(*limit);
    }
    if limits.is_empty() {
        Pagefile::None
    } else {
        Pagefile::Custom(limits.into_values().fold(0, u64::saturating_add))
    }
}

/// Extracts an uppercase drive designator (`"C:"`, `"G:"`) from a registry
/// pagefile path (handling `\??\` prefixes).
pub fn extract_drive(entry: &str) -> Option<String> {
    let trimmed = entry.trim().trim_start_matches(r"\??\");
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// Drives that have a system-managed pagefile according to `PagingFiles` (and
/// `ExistingPageFiles` when `PagingFiles` uses `?:\pagefile.sys`), falling back
/// to `sys_drive` when no explicit drive letter is present (VODKA `#236`).
pub fn managed_pagefile_drives(
    paging_files: &str,
    existing: Option<&str>,
    sys_drive: &str,
) -> Vec<String> {
    let mut drives = Vec::new();
    let mut saw_auto = false;
    for entry in split_multi_entries(paging_files) {
        if fixed_pagefile(entry).is_some() {
            continue;
        }
        if entry.trim_start_matches(r"\??\").starts_with('?') {
            saw_auto = true;
        } else if let Some(d) = extract_drive(entry)
            && !drives.contains(&d)
        {
            drives.push(d);
        }
    }
    if saw_auto
        && let Some(existing) = existing
    {
        for entry in split_multi_entries(existing) {
            if let Some(d) = extract_drive(entry)
                && !drives.contains(&d)
            {
                drives.push(d);
            }
        }
    }
    if drives.is_empty() {
        drives.push(extract_drive(sys_drive).unwrap_or_else(|| "C:".to_owned()));
    }
    drives
}

/// Evaluates pagefile safety given parsed state, total RAM (GiB), and the
/// managed drive with the largest free space (GiB).
pub fn assess_pagefile(
    state: Option<Pagefile>,
    ram_gb: f64,
    best_managed_drive: Option<(&str, f64)>,
) -> PagefileAssessment {
    let ram_mb = (ram_gb.max(0.0) * 1024.0) as u64;
    let min_commit_mb: u64 = 36 * 1024;
    let wanted_mb = min_commit_mb.saturating_sub(ram_mb).max(16 * 1024);

    match state {
        Some(Pagefile::Managed) => {
            if let Some((drive, free)) = best_managed_drive
                && free < 20.0
            {
                PagefileAssessment::WarnLowFreeSpace {
                    drive: drive.to_owned(),
                    free_gb: free,
                }
            } else {
                let extra = best_managed_drive
                    .map(|(d, f)| format!(" ({d} свободно {f:.0} ГБ)"))
                    .unwrap_or_default();
                PagefileAssessment::Ok(format!("По выбору системы{extra}."))
            }
        }
        Some(Pagefile::Custom(mb)) if mb >= wanted_mb => {
            PagefileAssessment::Ok(format!("Фиксированный, до {} ГБ.", mb / 1024))
        }
        Some(Pagefile::Custom(mb)) => PagefileAssessment::WarnTooSmall {
            max_mb: mb,
            commit_mb: ram_mb.saturating_add(mb),
            wanted_mb,
        },
        Some(Pagefile::None) => PagefileAssessment::WarnDisabled,
        None => PagefileAssessment::Unknown,
    }
}

/// Decodes a Windows `REG_MULTI_SZ` UTF-16 buffer into NUL-separated string
/// joined with `\0` (stopping at the double-NUL terminator).
pub fn decode_multi_sz_utf16(words: &[u16]) -> String {
    let mut entries = Vec::new();
    let mut start = 0usize;
    while start < words.len() {
        let len = words[start..]
            .iter()
            .position(|&w| w == 0)
            .unwrap_or(words.len() - start);
        if len == 0 {
            break;
        }
        let s = String::from_utf16_lossy(&words[start..start + len]);
        if !s.trim().is_empty() {
            entries.push(s);
        }
        start += len + 1;
    }
    entries.join("\0")
}

/// Extracts `GpuPreference=<n>` from one semicolon-delimited field.
fn gpu_preference_field(field: &str) -> Option<&str> {
    let (key, value) = field.split_once('=')?;
    key.trim()
        .eq_ignore_ascii_case("GpuPreference")
        .then(|| value.trim())
}

/// Checks critical game dump files (`game_scarlett_master.exe` MZ header,
/// `appdata0.rpf`, `data\ttdb\graphics\ttdb_graphics.ttpf`).
pub fn check_game_files(game_dir: &Path) -> CheckItem {
    let title = "Файлы игры";
    if game_dir.as_os_str().is_empty() {
        return CheckItem {
            title,
            status: CheckStatus::Info,
            detail: "Укажите папку с игрой вверху окна лаунчера.".to_owned(),
        };
    }
    let mut header = [0u8; 64];
    let exe_ok = File::open(game_dir.join(GAME_EXE))
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && header.starts_with(b"MZ");
    if !exe_ok {
        return CheckItem {
            title,
            status: CheckStatus::Bad,
            detail: format!(
                "Не удалось прочитать корректный MZ-заголовок {GAME_EXE}. Проверьте папку игры."
            ),
        };
    }
    let missing: Vec<&str> = GAME_FILES
        .iter()
        .filter(|(rel, _)| !game_dir.join(rel).is_file())
        .map(|(_, label)| *label)
        .collect();
    if missing.is_empty() {
        CheckItem {
            title,
            status: CheckStatus::Ok,
            detail: "game_scarlett_master.exe (MZ), appdata0.rpf и ttdb_graphics.ttpf на месте."
                .to_owned(),
        }
    } else {
        CheckItem {
            title,
            status: CheckStatus::Bad,
            detail: format!(
                "Отсутствуют: {}. Проверьте полноту копии игры.",
                missing.join(", ")
            ),
        }
    }
}

/// Matches running process image names (already lowercased) against a list.
pub fn find_running<'a>(list: &[(&str, &'a str)], procs: &[String]) -> Vec<&'a str> {
    let mut found: Vec<&'a str> = list
        .iter()
        .filter(|(exe, _)| procs.iter().any(|p| p == exe))
        .map(|(_, label)| *label)
        .collect();
    found.dedup();
    found
}

/// Windows GraphicsDrivers TDR values (`TdrLevel`, `TdrDelay`, `TdrDdiDelay`);
/// `None` means unset (Windows default: Level=3, Delay=2s, DdiDelay=5s).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TdrSettings {
    pub level: Option<u32>,
    pub delay: Option<u32>,
    pub ddi_delay: Option<u32>,
}

/// Evaluates Windows TDR registry settings for GPU hang recovery safety.
pub fn assess_tdr(tdr: TdrSettings) -> CheckItem {
    const TITLE: &str = "TDR (таймаут GPU)";
    let delay_str = tdr
        .delay
        .map_or_else(|| "2с (по умолч.)".to_owned(), |d| format!("{d}с"));
    let ddi_str = tdr
        .ddi_delay
        .map_or_else(|| "5с (по умолч.)".to_owned(), |d| format!("{d}с"));

    match tdr.level {
        Some(0) => CheckItem {
            title: TITLE,
            status: CheckStatus::Warn,
            detail: format!(
                "TdrLevel=0 (отключён — зависание GPU заморозит ПК вместо сброса; TdrDelay={delay_str}, TdrDdiDelay={ddi_str}). Удалите TdrLevel и нажмите «TDR 10с»."
            ),
        },
        Some(1) => CheckItem {
            title: TITLE,
            status: CheckStatus::Warn,
            detail: format!(
                "TdrLevel=1 (BSOD при таймауте GPU; TdrDelay={delay_str}, TdrDdiDelay={ddi_str}). Удалите TdrLevel и нажмите «TDR 10с»."
            ),
        },
        _ if tdr.delay.unwrap_or(2) < 10 => CheckItem {
            title: TITLE,
            status: CheckStatus::Warn,
            detail: format!(
                "TdrDelay={delay_str}, TdrDdiDelay={ddi_str} — короткий таймаут GPU; рекомендуется 10с (кнопка «TDR 10с» + перезагрузка)."
            ),
        },
        _ => CheckItem {
            title: TITLE,
            status: CheckStatus::Ok,
            detail: format!("TdrDelay={delay_str}, TdrDdiDelay={ddi_str} (OK)."),
        },
    }
}

/// Detects missing x86-64-v3 CPU instruction extensions required by VIctory.
#[cfg(target_arch = "x86_64")]
pub fn missing_x86_64_v3_features() -> Vec<&'static str> {
    macro_rules! detect {
        ($($feature:tt),+) => {
            [$(($feature, std::is_x86_feature_detected!($feature))),+]
        };
    }
    detect!("avx2", "fma", "bmi1", "bmi2", "f16c")
        .into_iter()
        .filter_map(|(name, present)| (!present).then_some(name))
        .collect()
}

#[cfg(not(target_arch = "x86_64"))]
pub fn missing_x86_64_v3_features() -> Vec<&'static str> {
    Vec::new()
}

/// Evaluates whether the host CPU satisfies the x86-64-v3 baseline.
pub fn assess_cpu_baseline(missing: &[&str]) -> CheckItem {
    const TITLE: &str = "Процессор (x86-64-v3)";
    if missing.is_empty() {
        CheckItem {
            title: TITLE,
            status: CheckStatus::Ok,
            detail: "Поддерживает x86-64-v3 (AVX2, FMA, BMI1, BMI2, F16C).".to_owned(),
        }
    } else {
        CheckItem {
            title: TITLE,
            status: CheckStatus::Bad,
            detail: format!(
                "Отсутствуют инструкции x86-64-v3: {} — возможен вылет 0xC000001D.",
                missing.join(", ").to_ascii_uppercase()
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// Direct Win32 API queries (zero child-process spawning for read-only checks)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

#[cfg(windows)]
fn read_hklm_multi_sz(subkey: &str, value_name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW,
    };

    let sub = wide(subkey);
    let val = wide(value_name);
    let mut bytes: u32 = 0;
    // SAFETY: NUL-terminated UTF-16 key and value names; size query passes null buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if rc != 0 {
        return None;
    }
    if bytes == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2) + 2];
    let mut cap = (buf.len() * 2) as u32;
    // SAFETY: `buf` is writable for `cap` bytes and receives NUL-terminated UTF-16 data.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut cap,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate((cap as usize) / 2);
    Some(decode_multi_sz_utf16(&buf))
}

#[cfg(not(windows))]
fn read_hklm_multi_sz(_subkey: &str, _value_name: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn read_hkcu_sz(subkey: &str, value_name: &str) -> Option<String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW,
    };

    let sub = wide(subkey);
    let val = wide(value_name);
    let mut bytes: u32 = 0;
    // SAFETY: NUL-terminated UTF-16 names; size query passes null buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Some(String::new());
    }
    if rc != 0 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2) + 1];
    let mut cap = (buf.len() * 2) as u32;
    // SAFETY: `buf` is writable for `cap` bytes.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut cap,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate((cap as usize) / 2);
    Some(
        String::from_utf16_lossy(&buf)
            .trim_end_matches('\0')
            .to_owned(),
    )
}

#[cfg(not(windows))]
fn read_hkcu_sz(_subkey: &str, _value_name: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn read_hklm_dword(subkey: &str, value_name: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW,
    };

    let sub = wide(subkey);
    let val = wide(value_name);
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    // SAFETY: NUL-terminated UTF-16 names and properly sized DWORD output buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            std::ptr::from_mut(&mut data).cast(),
            &mut size,
        )
    };
    (rc == 0 && size == size_of::<u32>() as u32).then_some(data)
}

#[cfg(not(windows))]
fn read_hklm_dword(_subkey: &str, _value_name: &str) -> Option<u32> {
    None
}

/// Reads `TdrLevel`, `TdrDelay`, and `TdrDdiDelay` natively from
/// `HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers`.
pub fn read_tdr_settings() -> TdrSettings {
    const SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers";
    TdrSettings {
        level: read_hklm_dword(SUBKEY, "TdrLevel"),
        delay: read_hklm_dword(SUBKEY, "TdrDelay"),
        ddi_delay: read_hklm_dword(SUBKEY, "TdrDdiDelay"),
    }
}

/// Queries available free space in GiB for `path` via `GetDiskFreeSpaceExW`.
/// If `path` does not exist yet, walks up to the drive root (e.g. `C:\`).
#[cfg(windows)]
pub fn free_gb(path: &Path) -> Option<f64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let probe = if path.exists() {
        path.to_path_buf()
    } else {
        let drive = extract_drive(&path.to_string_lossy())?;
        std::path::PathBuf::from(format!("{drive}\\"))
    };
    let w = wide(&probe.to_string_lossy());
    let mut avail: u64 = 0;
    // SAFETY: `w` is NUL-terminated UTF-16 and `avail` is a valid out-pointer.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            w.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(avail as f64 / (1u64 << 30) as f64)
}

#[cfg(not(windows))]
pub fn free_gb(_path: &Path) -> Option<f64> {
    None
}

/// Queries physical RAM (GiB) via `GlobalMemoryStatusEx`.
#[cfg(windows)]
pub fn total_ram_gb() -> f64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `dwLength` is initialized to the exact struct size.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 {
        mem.ullTotalPhys as f64 / (1u64 << 30) as f64
    } else {
        0.0
    }
}

#[cfg(not(windows))]
pub fn total_ram_gb() -> f64 {
    0.0
}

/// Queries running process image names (lowercased) via
/// `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)`.
#[cfg(windows)]
pub fn running_processes() -> Vec<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: standard ToolHelp snapshot of system processes.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return Vec::new();
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut procs = Vec::new();
    // SAFETY: `snap` is a valid snapshot handle and `entry.dwSize` is set.
    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_ascii_lowercase();
            if !name.is_empty() {
                procs.push(name);
            }
            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    // SAFETY: `snap` was validated non-null and not `INVALID_HANDLE_VALUE`.
    unsafe { CloseHandle(snap) };
    procs
}

#[cfg(not(windows))]
pub fn running_processes() -> Vec<String> {
    Vec::new()
}

/// Queries GPU hardware facts (adapter count, primary GPU name/VRAM, NVIDIA
/// UMD driver version) via DXGI + physical RAM via `GlobalMemoryStatusEx`.
#[cfg(windows)]
pub fn query_hardware_facts() -> HardwareFacts {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIDevice, IDXGIFactory1,
    };
    use windows::core::Interface;

    let mut facts = HardwareFacts {
        ram_gb: total_ram_gb(),
        ..HardwareFacts::default()
    };

    // SAFETY: `CreateDXGIFactory1` creates a DXGI 1.1 factory; Win10/11 safe.
    let factory: Option<IDXGIFactory1> = unsafe { CreateDXGIFactory1().ok() };
    if let Some(factory) = factory {
        let mut hardware = Vec::new();
        for idx in 0.. {
            // SAFETY: valid factory pointer, breaks on `DXGI_ERROR_NOT_FOUND`.
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
                break;
            };
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            // Skip virtual/remote adapters with zero VRAM and non-GPU vendors.
            if desc.DedicatedVideoMemory == 0
                && !matches!(desc.VendorId, 0x10de | 0x1002 | 0x8086)
            {
                continue;
            }
            hardware.push((adapter, desc));
        }
        facts.adapter_count = hardware.len();
        if let Some((adapter, desc)) = hardware.first() {
            facts.gpu_name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_owned();
            facts.vendor_id = desc.VendorId;
            facts.vram_gb = desc.DedicatedVideoMemory as f64 / (1u64 << 30) as f64;
            if desc.VendorId == 0x10de {
                // SAFETY: querying UMD version for `IDXGIDevice` on a live adapter.
                if let Ok(umd) = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) } {
                    facts.nvidia_driver = Some(nvidia_version(umd as u64));
                }
            }
        }
    }
    facts
}

#[cfg(not(windows))]
pub fn query_hardware_facts() -> HardwareFacts {
    HardwareFacts::default()
}

/// Runs the live multi-drive Windows pagefile check using `RegGetValueW`,
/// `GlobalMemoryStatusEx`, and `GetDiskFreeSpaceExW`.
pub fn check_pagefile_live(ram_gb: f64) -> PagefileAssessment {
    const SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management";
    let raw = read_hklm_multi_sz(SUBKEY, "PagingFiles");
    let state = raw.as_deref().map(parse_pagefile);
    let best_managed = if state == Some(Pagefile::Managed) {
        let existing = read_hklm_multi_sz(SUBKEY, "ExistingPageFiles");
        let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
        let drives = managed_pagefile_drives(
            raw.as_deref().unwrap_or(""),
            existing.as_deref(),
            &sys_drive,
        );
        drives
            .into_iter()
            .filter_map(|d| {
                let free = free_gb(Path::new(&format!("{d}\\")))?;
                Some((d, free))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    } else {
        None
    };
    assess_pagefile(
        state,
        ram_gb,
        best_managed.as_ref().map(|(d, f)| (d.as_str(), *f)),
    )
}

/// Runs all pure-Win32 PC health checks (< 10 ms) for the Tab 3 «Проверить ПК» button.
pub fn run_pc_health_report(cfg: &LauncherConfig, launcher_dir: &Path) -> PcHealthReport {
    let facts = query_hardware_facts();
    let procs = running_processes();
    let mut items = Vec::new();

    // 1. GPU + NVIDIA driver version
    if facts.gpu_name.is_empty() {
        items.push(CheckItem {
            title: "Видеокарта",
            status: CheckStatus::Info,
            detail: "Не удалось определить через DXGI.".to_owned(),
        });
    } else {
        let mut detail = format!("{} · {:.1} ГБ VRAM", facts.gpu_name, facts.vram_gb);
        let mut status = CheckStatus::Ok;
        if let Some((maj, min)) = facts.nvidia_driver {
            detail.push_str(&format!(" · драйвер NVIDIA {maj}.{min:02}"));
            if (maj, min) < MIN_NVIDIA_DRIVER {
                status = CheckStatus::Warn;
                detail.push_str(&format!(
                    " (старше {}.{:02} — рекомендуется обновить)",
                    MIN_NVIDIA_DRIVER.0, MIN_NVIDIA_DRIVER.1
                ));
            }
        }
        items.push(CheckItem {
            title: "Видеокарта",
            status,
            detail,
        });
    }

    // 2. CPU x86-64-v3 (AVX2 / FMA / BMI1 / BMI2 / F16C) baseline
    items.push(assess_cpu_baseline(&missing_x86_64_v3_features()));

    // 3. Multi-GPU UserGpuPreferences (when >= 2 adapters)
    if facts.adapter_count >= 2
        && let Some(exe) = find_victory_exe(launcher_dir)
    {
        let raw = read_hkcu_sz(
            r"Software\Microsoft\DirectX\UserGpuPreferences",
            &exe.to_string_lossy(),
        );
        let (status, detail) = match raw {
            Some(ref val)
                if val.split(';').find_map(gpu_preference_field) == Some("2") =>
            {
                (
                    CheckStatus::Ok,
                    "Назначена высокопроизводительная GPU (GpuPreference=2).".to_owned(),
                )
            }
            Some(_) => (
                CheckStatus::Warn,
                format!(
                    "Найдено {} видеоадаптера(ов): назначьте {} на «Высокая производительность» в настройках графики Windows.",
                    facts.adapter_count,
                    exe.file_name().unwrap_or_default().to_string_lossy()
                ),
            ),
            None => (CheckStatus::Info, "Не удалось прочитать UserGpuPreferences.".to_owned()),
        };
        items.push(CheckItem {
            title: "Выбор GPU (Multi-GPU)",
            status,
            detail,
        });
    }

    // 3. Pagefile (multi-drive)
    let pf = check_pagefile_live(facts.ram_gb);
    let pf_item = match pf {
        PagefileAssessment::Ok(detail) => CheckItem {
            title: "Файл подкачки",
            status: CheckStatus::Ok,
            detail,
        },
        PagefileAssessment::WarnLowFreeSpace { drive, free_gb } => CheckItem {
            title: "Файл подкачки",
            status: CheckStatus::Warn,
            detail: format!(
                "По выбору системы, но на {drive} свободно {free_gb:.1} ГБ (нужно >= 20 ГБ)."
            ),
        },
        PagefileAssessment::WarnTooSmall {
            max_mb,
            commit_mb,
            wanted_mb,
        } => CheckItem {
            title: "Файл подкачки",
            status: CheckStatus::Bad,
            detail: format!(
                "Фиксированный и малый ({} ГБ; commit ~{} ГБ; нужно >= {} ГБ) — риск os error 1455.",
                max_mb / 1024,
                commit_mb / 1024,
                wanted_mb.div_ceil(1024)
            ),
        },
        PagefileAssessment::WarnDisabled => CheckItem {
            title: "Файл подкачки",
            status: CheckStatus::Bad,
            detail: "Отключён! Высокий риск вылетов os error 1455 / 0xC0000409.".to_owned(),
        },
        PagefileAssessment::Unknown => CheckItem {
            title: "Файл подкачки",
            status: CheckStatus::Info,
            detail: "Не удалось прочитать из реестра.".to_owned(),
        },
    };
    items.push(pf_item);

    // 4. HAGS
    let (hags_status, hags_detail) = match hags_enabled() {
        Some(true) => (
            CheckStatus::Ok,
            "Включён (HwSchMode=2, DLSS Frame Generation доступен).".to_owned(),
        ),
        Some(false) => (
            CheckStatus::Warn,
            "Выключен (HwSchMode=1 — DLSS Frame Generation не запустится).".to_owned(),
        ),
        None => (
            CheckStatus::Info,
            "Ключ HwSchMode не задан (системное значение по умолчанию).".to_owned(),
        ),
    };
    items.push(CheckItem {
        title: "HAGS",
        status: hags_status,
        detail: hags_detail,
    });

    // 4b. Windows GPU TDR timeout (`GraphicsDrivers\TdrLevel|TdrDelay|TdrDdiDelay`)
    items.push(assess_tdr(read_tdr_settings()));

    // 5. NVIDIA shader heap (`victory.exe nv-profile --check`)
    if facts.vendor_id == 0x10de {
        let rec = recommended_nv_heap_mb(facts.vram_gb);
        let (nv_status, nv_detail) = match runner::check_nv_profile(launcher_dir) {
            NvProfileCheck::Ok => (
                CheckStatus::Ok,
                "NVIDIA shader heap увеличен (>= 1024 МБ).".to_owned(),
            ),
            NvProfileCheck::NeedsSetup => (
                CheckStatus::Warn,
                format!(
                    "Стандартные 512 МБ — рекомендуется применить {rec} МБ (защита от 0x887A0005)."
                ),
            ),
            NvProfileCheck::NotNvidia => (
                CheckStatus::Info,
                "NVAPI недоступен / не NVIDIA.".to_owned(),
            ),
            NvProfileCheck::Unavailable => (
                CheckStatus::Info,
                "Не удалось проверить (victory.exe отсутствует или не поддерживает --check)."
                    .to_owned(),
            ),
        };
        items.push(CheckItem {
            title: "NVIDIA nv-profile",
            status: nv_status,
            detail: nv_detail,
        });
    }

    // 6. RAM (>= 16 GB) & Cache-drive free space (>= 20 GB)
    let mut mem_parts = Vec::new();
    let mut mem_status = CheckStatus::Ok;
    if facts.ram_gb > 0.0 {
        if facts.ram_gb < 15.0 {
            mem_status = CheckStatus::Warn;
            mem_parts.push(format!(
                "ОЗУ {:.0} ГБ (рекомендуется >= 16 ГБ)",
                facts.ram_gb
            ));
        } else {
            mem_parts.push(format!("ОЗУ {:.0} ГБ", facts.ram_gb));
        }
    }
    let cache_path = Path::new(cfg.cache_dir.trim());
    if !cache_path.as_os_str().is_empty()
        && let Some(free) = free_gb(cache_path)
    {
        if free < 20.0 {
            mem_status = CheckStatus::Warn;
            mem_parts.push(format!("на диске кэша свободно {free:.1} ГБ (нужно >= 20 ГБ)"));
        } else {
            mem_parts.push(format!("на диске кэша свободно {free:.0} ГБ"));
        }
    }
    items.push(CheckItem {
        title: "ОЗУ и диск кэша",
        status: mem_status,
        detail: if mem_parts.is_empty() {
            "Не удалось определить.".to_owned()
        } else {
            mem_parts.join("; ")
        },
    });

    // 7. Critical game files
    items.push(check_game_files(Path::new(cfg.game_dir.trim())));

    // 8. Conflicting controller remappers
    let remappers = find_running(REMAPPERS, &procs);
    items.push(if remappers.is_empty() {
        CheckItem {
            title: "Ремапперы геймпада",
            status: CheckStatus::Ok,
            detail: "Конфликтующих процессов не запущено.".to_owned(),
        }
    } else {
        CheckItem {
            title: "Ремапперы геймпада",
            status: CheckStatus::Warn,
            detail: format!(
                "Запущены: {} — могут дублировать или путать кнопки (закройте на время игры).",
                remappers.join(", ")
            ),
        }
    });

    // 9. Conflicting overlays
    let overlays = find_running(OVERLAYS, &procs);
    items.push(if overlays.is_empty() {
        CheckItem {
            title: "Оверлеи (RTSS / AB)",
            status: CheckStatus::Ok,
            detail: "RTSS / MSI Afterburner не запущены.".to_owned(),
        }
    } else {
        CheckItem {
            title: "Оверлеи (RTSS / AB)",
            status: CheckStatus::Warn,
            detail: format!(
                "Запущены: {} — могут вызывать вылеты Frame Generation или снижать FPS.",
                overlays.join(", ")
            ),
        }
    });

    let worst = items
        .iter()
        .map(|i| i.status)
        .max()
        .unwrap_or(CheckStatus::Ok);
    PcHealthReport { items, worst }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagefile_values_and_multi_drive_parsing() {
        assert_eq!(parse_pagefile(r"?:\pagefile.sys"), Pagefile::Managed);
        assert_eq!(parse_pagefile(r"C:\pagefile.sys 0 0"), Pagefile::Managed);
        assert_eq!(
            parse_pagefile(r"C:\pagefile.sys 16 4096"),
            Pagefile::Custom(4096)
        );
        assert_eq!(
            parse_pagefile("C:\\pagefile.sys 1024 2048\0D:\\pagefile.sys 8192 32768"),
            Pagefile::Custom(34816)
        );
        assert_eq!(
            parse_pagefile(r"C:\pagefile.sys 1024 2048\0D:\pagefile.sys 8192 32768"),
            Pagefile::Custom(34816)
        );
        assert_eq!(parse_pagefile(""), Pagefile::None);

        // Issue #236: non-C: managed drives & `\??\` prefixes.
        assert_eq!(
            managed_pagefile_drives(r"g:\pagefile.sys 0 0", None, "C:"),
            vec!["G:"]
        );
        assert_eq!(
            managed_pagefile_drives(r"C:\pagefile.sys 1024 2048\0G:\pagefile.sys 0 0", None, "C:"),
            vec!["G:"]
        );
        assert_eq!(
            managed_pagefile_drives(r"?:\pagefile.sys", Some(r"\??\G:\pagefile.sys"), "C:"),
            vec!["G:"]
        );
        assert_eq!(
            managed_pagefile_drives(r"?:\pagefile.sys", None, "C:"),
            vec!["C:"]
        );
    }

    #[test]
    fn fixed_pagefiles_deduplicate_and_saturate() {
        assert_eq!(
            parse_pagefile(r"C:\pagefile.sys 16 4096\0\??\c:\PAGEFILE.SYS 16 2048"),
            Pagefile::Custom(4096)
        );
        assert_eq!(
            parse_pagefile(r"D:\Page Files\one.sys 16 4096\0D:\Page Files\two.sys 16 2048"),
            Pagefile::Custom(6144)
        );
        assert_eq!(
            parse_pagefile(r"C:\pagefile.sys 16 18446744073709551615\0D:\pagefile.sys 16 4096"),
            Pagefile::Custom(u64::MAX)
        );
        assert_eq!(
            parse_pagefile(r"C:\pagefile.sys 16 4096\0D:\pagefile.sys 0 0"),
            Pagefile::Managed
        );
    }

    #[test]
    fn decode_multi_sz_utf16_handles_double_nul() {
        let mut words: Vec<u16> = "C:\\pagefile.sys 0 0".encode_utf16().collect();
        words.push(0);
        words.extend("D:\\pagefile.sys 4096 8192".encode_utf16());
        words.push(0);
        words.push(0);
        let decoded = decode_multi_sz_utf16(&words);
        assert_eq!(
            decoded,
            "C:\\pagefile.sys 0 0\0D:\\pagefile.sys 4096 8192"
        );
        assert_eq!(parse_pagefile(&decoded), Pagefile::Managed);
    }

    #[test]
    fn pagefile_assessment_enforces_thresholds() {
        // 16 GB RAM -> wants max(16 GiB, 36 - 16 = 20 GiB) = 20 GiB.
        assert!(matches!(
            assess_pagefile(Some(Pagefile::None), 16.0, None),
            PagefileAssessment::WarnDisabled
        ));
        assert!(matches!(
            assess_pagefile(Some(Pagefile::Custom(16 * 1024)), 16.0, None),
            PagefileAssessment::WarnTooSmall { wanted_mb: 20480, .. }
        ));
        assert!(matches!(
            assess_pagefile(Some(Pagefile::Custom(20 * 1024)), 16.0, None),
            PagefileAssessment::Ok(_)
        ));
        // 32 GB RAM -> wants max(16 GiB, 4 GiB) = 16 GiB.
        assert!(matches!(
            assess_pagefile(Some(Pagefile::Custom(8 * 1024)), 32.0, None),
            PagefileAssessment::WarnTooSmall { wanted_mb: 16384, .. }
        ));
        assert!(matches!(
            assess_pagefile(Some(Pagefile::Custom(16 * 1024)), 32.0, None),
            PagefileAssessment::Ok(_)
        ));
        // Managed drive with < 20 GiB free warns.
        assert!(matches!(
            assess_pagefile(Some(Pagefile::Managed), 32.0, Some(("G:", 12.5))),
            PagefileAssessment::WarnLowFreeSpace { ref drive, .. } if drive == "G:"
        ));
        assert!(matches!(
            assess_pagefile(Some(Pagefile::Managed), 32.0, Some(("G:", 45.0))),
            PagefileAssessment::Ok(_)
        ));
    }

    #[test]
    fn nvidia_version_and_heap_recommendation() {
        let umd = (32u64 << 48) | (15 << 16) | 7216;
        assert_eq!(nvidia_version(umd), (572, 16));
        assert_eq!(recommended_nv_heap_mb(8.0), 1024);
        assert_eq!(recommended_nv_heap_mb(10.0), 1024);
        assert_eq!(recommended_nv_heap_mb(12.0), 2048);
        assert_eq!(recommended_nv_heap_mb(24.0), 2048);
    }

    #[test]
    fn game_files_require_valid_dos_header_and_startup_files() {
        assert_eq!(check_game_files(Path::new("")).status, CheckStatus::Info);
        let dir = std::env::temp_dir().join(format!(
            "victory-pccheck-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for (rel, _) in GAME_FILES {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"fixture").unwrap();
        }
        let exe = dir.join(GAME_EXE);
        assert_eq!(check_game_files(&dir).status, CheckStatus::Bad);
        std::fs::write(&exe, b"MZ").unwrap(); // too short
        assert_eq!(check_game_files(&dir).status, CheckStatus::Bad);
        let mut hdr = [0u8; 64];
        hdr[..2].copy_from_slice(b"MZ");
        std::fs::write(&exe, hdr).unwrap();
        assert_eq!(check_game_files(&dir).status, CheckStatus::Ok);
        std::fs::remove_file(dir.join(GAME_FILES[0].0)).unwrap();
        assert_eq!(check_game_files(&dir).status, CheckStatus::Bad);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remapper_and_overlay_detection_deduplicates() {
        let procs = vec![
            "explorer.exe".to_owned(),
            "rewasd.exe".to_owned(),
            "rewasdengine.exe".to_owned(),
            "ds4windows.exe".to_owned(),
            "rtss.exe".to_owned(),
        ];
        assert_eq!(find_running(REMAPPERS, &procs), vec!["DS4Windows", "reWASD"]);
        assert_eq!(
            find_running(OVERLAYS, &procs),
            vec!["RivaTuner Statistics Server"]
        );
    }

    #[test]
    fn tdr_and_cpu_baseline_assessments_flag_risks_and_accept_good_configs() {
        let def = assess_tdr(TdrSettings::default());
        assert_eq!(def.status, CheckStatus::Warn);
        assert!(def.detail.contains("2с") && def.detail.contains("TDR 10с"), "{}", def.detail);

        let lvl0 = assess_tdr(TdrSettings {
            level: Some(0),
            delay: Some(10),
            ddi_delay: None,
        });
        assert_eq!(lvl0.status, CheckStatus::Warn);
        assert!(lvl0.detail.contains("TdrLevel=0"), "{}", lvl0.detail);

        let lvl1 = assess_tdr(TdrSettings {
            level: Some(1),
            delay: Some(10),
            ddi_delay: Some(10),
        });
        assert_eq!(lvl1.status, CheckStatus::Warn);
        assert!(lvl1.detail.contains("TdrLevel=1"), "{}", lvl1.detail);

        let short = assess_tdr(TdrSettings {
            level: Some(3),
            delay: Some(5),
            ddi_delay: Some(10),
        });
        assert_eq!(short.status, CheckStatus::Warn);
        assert!(short.detail.contains("TdrDelay=5с"), "{}", short.detail);

        let good = assess_tdr(TdrSettings {
            level: Some(3),
            delay: Some(10),
            ddi_delay: Some(10),
        });
        assert_eq!(good.status, CheckStatus::Ok);
        assert!(good.detail.contains("TdrDelay=10с"), "{}", good.detail);

        let cpu_ok = assess_cpu_baseline(&[]);
        assert_eq!(cpu_ok.status, CheckStatus::Ok);
        assert!(cpu_ok.detail.contains("AVX2"), "{}", cpu_ok.detail);

        let cpu_bad = assess_cpu_baseline(&["avx2", "fma"]);
        assert_eq!(cpu_bad.status, CheckStatus::Bad);
        assert!(
            cpu_bad.detail.contains("AVX2, FMA") && cpu_bad.detail.contains("0xC000001D"),
            "{}",
            cpu_bad.detail
        );
    }
}
