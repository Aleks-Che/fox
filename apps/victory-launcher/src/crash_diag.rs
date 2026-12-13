//! Post-exit crash classifier for `victory.exe` runs (`crashes.log` + run log).
//!
//! Ported from VODKA (`launcher/src-tauri/src/process.rs`, GPL-3.0-or-later)
//! and adapted for VIctory (`VIctory:` / `victory:` / `larp:` log prefixes,
//! `victory-image-*.dll` / `game_scarlett_master.exe`, Russian diagnostics, no
//! `MFG-Unlocker` references).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Title directory name under `<data_dir>` where `crashes.log` and saves live.
pub const TITLE_ID: &str = "7952987A";

/// Maximum tail bytes read from `crashes.log` or `last-run-prof-rt.log`.
const LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Which launcher action exited with a non-zero status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
    Play,
    Shaders,
}

impl RunKind {
    pub fn stopped(self) -> &'static str {
        match self {
            Self::Play => "Игра остановилась",
            Self::Shaders => "Прогрев шейдеров остановился",
        }
    }

    pub fn ended(self) -> &'static str {
        match self {
            Self::Play => "Игра завершилась",
            Self::Shaders => "Прогрев шейдеров завершился",
        }
    }
}

/// Structured diagnosis produced after a child process exits with an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashDiagnosis {
    pub kind: RunKind,
    pub exit_code: Option<i32>,
    pub summary: String,
    pub logs_dir: PathBuf,
}

impl CrashDiagnosis {
    /// Short one-line banner suitable for the launcher status bar.
    pub fn status_line(&self) -> String {
        let first = self
            .summary
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(&self.summary);
        let mut short: String = first.chars().take(120).collect();
        if short.len() < first.len() {
            short.push('…');
        }
        short
    }
}

/// Resolves VIctory's default data directory (`VICTORY_DATA_DIR`, else
/// `%LOCALAPPDATA%\victory\data`), matching `victory-core::Config`.
pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VICTORY_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("victory").join("data");
    }
    PathBuf::from(r"C:\VIctory\data")
}

/// Extracts the most recent crash record from `crashes.log` belonging to
/// `pid` and written at or after `started` (Unix seconds).
///
/// The loader appends one timestamped record per panic or fault:
/// `unix time <secs>, process <pid>\n<body>`. A stack trace alone can exceed
/// 24 lines, and a previous run may be only seconds old.
pub fn latest_crash_record(text: &str, pid: u32, started: u64) -> Option<&str> {
    text.rsplit("unix time ").find_map(|record| {
        let (header, body) = record.split_once('\n')?;
        let (time, process) = header.trim_end().split_once(", process ")?;
        (process.parse::<u32>().ok()? == pid && time.parse::<u64>().ok()? >= started)
            .then_some(body.trim())
    })
}

/// Reads at most the last `max_bytes` of `path` as lossy UTF-8.
pub fn read_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Extracts the last Rust panic message line from a crash record or run log.
pub fn extract_panic_line(text: &str) -> Option<String> {
    text.lines().rev().find_map(|raw| {
        let line = strip_runtime_prefix(raw.trim());
        let lower = line.to_ascii_lowercase();
        if lower.contains("panicked at ") || lower.starts_with("panic on thread") {
            Some(line.to_owned())
        } else {
            None
        }
    })
}

fn strip_runtime_prefix(line: &str) -> &str {
    for prefix in ["VIctory: ", "victory: ", "larp: ", "VIctory:", "victory:", "larp:"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest.trim_start();
        }
    }
    line
}

/// Classifies a completed non-zero process exit by inspecting
/// `<data_dir>\7952987A\crashes.log` (scoped to `pid` and `started_unix`) and
/// optionally the tail of `last-run-prof-rt.log`.
pub fn diagnose_exit(
    kind: RunKind,
    exit_code: Option<i32>,
    pid: u32,
    started_unix: u64,
    data_dir: &Path,
    work_dir: &Path,
    log_path: Option<&Path>,
) -> CrashDiagnosis {
    let mut logs_dir = data_dir.join(TITLE_ID);
    let crash_record = [data_dir, work_dir]
        .into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            let title_dir = dir.join(TITLE_ID);
            let text = read_tail(&title_dir.join("crashes.log"), LOG_TAIL_BYTES)?;
            let record = latest_crash_record(&text, pid, started_unix)?.to_owned();
            logs_dir = title_dir;
            Some(record)
        })
        .unwrap_or_default();

    let run_log_tail = log_path
        .and_then(|p| read_tail(p, LOG_TAIL_BYTES))
        .unwrap_or_default();

    if !logs_dir.is_dir() {
        logs_dir = work_dir.to_path_buf();
    }

    // Prefer panic lines from the PID-scoped crash record, falling back to the
    // dedicated run log written by this launch.
    let panic = extract_panic_line(&crash_record)
        .or_else(|| extract_panic_line(&run_log_tail));

    // Combine crash record and run log tail (putting the scoped crash record
    // last so `fault_site`'s reverse scan prefers it over anything earlier).
    let combined = match (run_log_tail.is_empty(), crash_record.is_empty()) {
        (true, true) => String::new(),
        (true, false) => crash_record,
        (false, true) => run_log_tail,
        (false, false) => format!("{run_log_tail}\n{crash_record}"),
    };

    let summary = diagnose_run(kind, exit_code, panic.as_deref(), &combined);
    CrashDiagnosis {
        kind,
        exit_code,
        summary,
        logs_dir,
    }
}

/// Recognizes mapped title image names (`victory-image-*.dll`, `larp-image-*.dll`,
/// or `game_scarlett_master.exe`) in lowercased module tokens.
fn is_game_module(module_lower: &str) -> bool {
    (module_lower.starts_with("victory-image-") && module_lower.ends_with(".dll"))
        || (module_lower.starts_with("larp-image-") && module_lower.ends_with(".dll"))
        || module_lower == "game_scarlett_master.exe"
}

fn extract_archive_offset(line: &str) -> Option<u64> {
    let (_, rest) = line.split_once("offset=")?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse::<u64>().ok()
}

/// Detects unrecovered `#927` `packs.rpf` zlib decompression failures in a
/// lowercased run log (`>= 2` `dstorage: request failed: zlib` lines mentioning
/// `packs.rpf` and `0x8007000d`, clearing recovered offsets if `zlib-rs` retry
/// later succeeded).
pub fn has_packs_rpf_read_failure(lower: &str) -> bool {
    let mut failures: Vec<Option<u64>> = Vec::new();
    for line in lower.lines() {
        if line.contains("dstorage: request failed: zlib")
            && line.contains("packs.rpf")
            && line.contains("0x8007000d")
        {
            failures.push(extract_archive_offset(line));
        } else if line.contains("dstorage: retried archive read with zlib-rs")
            && line.contains("packs.rpf")
            && line.contains("recovered=true")
        {
            match extract_archive_offset(line) {
                Some(off) => failures.retain(|entry| *entry != Some(off)),
                None => failures.clear(),
            }
        }
    }
    failures.len() >= 2
}

/// Matches only the last unhandled exception header, never a stack caller or a
/// first-chance exception. Accepts optional `VIctory:` / `victory:` / `larp:`
/// prefixes (note: `lower` is already ASCII-lowercased).
pub fn fault_site(lower: &str, code: u32) -> Option<(&str, u64)> {
    let header = lower.lines().rev().find_map(|line| {
        let line = line.trim();
        let line = line
            .strip_prefix("victory:")
            .or_else(|| line.strip_prefix("larp:"))
            .map_or(line, str::trim_start);
        line.strip_prefix("unhandled exception ")
    })?;
    let (reported, location) = header.split_once(" at ")?;
    if u32::from_str_radix(reported.strip_prefix("0x")?, 16).ok()? != code {
        return None;
    }
    let token = location.split_whitespace().next()?;
    let (module, offset) = token.rsplit_once("+0x")?;
    if token.len() > 120
        || module.is_empty()
        || !offset.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some((module, u64::from_str_radix(offset, 16).ok()?))
}

/// VIctory stopped on an internal Rust panic. Panics on FFI/title threads
/// abort with `0xC0000409` or exit code `101`, which must not be misclassified
/// as a VRAM, pagefile, or GPU driver problem.
pub fn diagnose_panic(kind: RunKind, code: Option<i32>, panic: &str) -> String {
    let code = code
        .map(|raw| format!(" ({:#010x})", raw as u32))
        .unwrap_or_default();
    let mut at: String = panic.chars().take(160).collect();
    if at.len() < panic.len() {
        at.push('…');
    }
    format!(
        "{} из-за внутренней ошибки VIctory{code}: {at}.\n\nСоберите архив логов (кнопка «Собрать логи (zip)») и проверьте crashes.log.",
        kind.stopped()
    )
}

/// Classifies a non-zero exit into an actionable Russian explanation and fix.
pub fn diagnose_run(
    kind: RunKind,
    code: Option<i32>,
    panic: Option<&str>,
    crash_tail: &str,
) -> String {
    let Some(raw) = code else {
        return format!("{} неожиданно.", kind.ended());
    };
    let hex = raw as u32;
    let lower = crash_tail.to_ascii_lowercase();

    if matches!(hex, 0x887A_0005..=0x887A_0007) {
        return format!(
            "Сбой видеодрайвера / сброс GPU (0x{hex:08X}).\n\n\
             Рекомендации: примените NVIDIA shader heap (вкладка «Диагностика и ПК» -> 1024/2048 МБ), \
             обновите драйвер видеокарты, на 8 ГБ картах используйте профиль Series S и закройте оверлеи (RTSS / Afterburner)."
        );
    }

    if lower.contains("os error 1455")
        || lower.contains("paging file is too small")
        || lower.contains("windows commit limit reached")
    {
        return "Нехватка виртуальной памяти / файла подкачки Windows (os error 1455).\n\n\
                Исчерпан лимит выделения памяти (commit limit). Установите файл подкачки Windows в режим \
                «Размер по выбору системы» (свободно не менее 20 ГБ на диске), закройте тяжёлые программы и перезагрузите ПК."
            .to_owned();
    }

    if lower.contains("llvm error: out of memory") {
        return format!(
            "{}: компилятору LLVM не хватило памяти (0x{hex:08X}).\n\n\
             Закройте браузеры и тяжёлые приложения, убедитесь что файл подкачки Windows в режиме «По выбору системы» и повторите запуск.",
            kind.stopped()
        );
    }

    // Mip and audio workers can recover from panics. A subsequent unhandled
    // exception, GPU failure, or unrelated exit code takes precedence over it.
    if matches!(hex, 101 | 0xC000_0409) && !lower.contains("unhandled exception ") {
        if lower.contains("host gpu failure")
            || lower.contains("device removed")
            || ["0x887a0005", "0x887a0006", "0x887a0007"]
                .iter()
                .any(|c| lower.contains(c))
        {
            return format!(
                "{} после сбоя GPU (код 0x{hex:08X}).\n\n\
                 Проверьте драйвер видеокарты, примените nv-profile (1024/2048 МБ) и посмотрите детали ошибки в crashes.log / last-run-prof-rt.log.",
                kind.stopped()
            );
        }
        if let Some(panic_msg) = panic {
            return diagnose_panic(kind, code, panic_msg);
        }
    }

    let site = fault_site(&lower, hex);
    let module = site.map_or("", |(name, _)| name);
    let game_offset = site.and_then(|(name, offset)| is_game_module(name).then_some(offset));

    match hex {
        0xC000_001D => {
            let location = site
                .map(|(name, offset)| format!(" в {name}+0x{offset:x}"))
                .unwrap_or_default();
            format!(
                "{} на недопустимой инструкции процессора (0xC000001D){location}.\n\n\
                 Убедитесь, что CPU поддерживает AVX2, и приложите модель процессора и архив логов (zip-logs) при обращении.",
                kind.stopped()
            )
        }
        0xC000_0005 if kind == RunKind::Shaders => {
            "Прогрев шейдеров завершился сбоем (0xC0000005).\n\n\
             Запустите снова — уже переведённые шейдеры сохранены в кэше и прогрев продолжится с места остановки. \
             Если сбой повторяется: обновите драйвер GPU, включите файл подкачки «По выбору системы» и закройте тяжёлые программы."
                .to_owned()
        }
        0xC000_0005 => {
            if matches!(game_offset, Some(0x221_5c35 | 0x23c_f683)) {
                "Сработал 30-секундный сторожевой таймер зависания игры (0xC0000005).\n\n\
                 Кадр или первичная компиляция шейдеров/пайплайнов длились дольше 30 секунд. \
                 Просто запустите игру снова — уже скомпилированные шейдеры сохранены! Если происходит в игре, закройте фоновые приложения и проверьте crashes.log."
                    .to_owned()
            } else if module == "amdxc64.dll" {
                "Вылет (0xC0000005) в компиляторе шейдеров AMD (amdxc64.dll).\n\n\
                 Обновите драйвер AMD Radeon, очистите папку кэша шейдеров и попробуйте профиль Xbox Series S."
                    .to_owned()
            } else if matches!(module, "nvwgf2umx.dll" | "sl.interposer.dll")
                || module.starts_with("sl.")
            {
                "Вылет (0xC0000005) в драйвере NVIDIA или Streamline (nvwgf2umx.dll / sl.interposer.dll).\n\n\
                 Попробуйте отключить Frame Generation (или DLSS Ray Reconstruction), примените nv-profile (1024/2048 МБ) и обновите драйвер NVIDIA."
                    .to_owned()
            } else if game_offset.is_some() {
                "Вылет (0xC0000005 — нарушение доступа) внутри кода игры.\n\n\
                 Проверьте, что файл подкачки Windows в режиме «По выбору системы» (с достаточным местом на диске), \
                 и проверьте целостность .rpf архивов игры."
                    .to_owned()
            } else {
                "Вылет (0xC0000005 — нарушение доступа к памяти).\n\n\
                 Проверьте файл подкачки Windows («По выбору системы»), попробуйте отключить Frame Generation \
                 и посмотрите точный модуль сбоя в 7952987A\\crashes.log."
                    .to_owned()
            }
        }
        0xC000_0409 => {
            format!(
                "{} аварийно (0xC0000409 — fast-fail стека/буфера).\n\n\
                 Сам по себе этот код не называет точную причину (часто связан с нехваткой файла подкачки, переполнением стека или сбоем драйвера). \
                 Проверьте crashes.log и last-run-prof-rt.log.",
                kind.ended()
            )
        }
        0x8000_0003 => {
            if game_offset == Some(0x3e4_2541) {
                "Ассерт игры (0x80000003): отсутствует файл data\\ttdb\\graphics\\ttdb_graphics.ttpf в папке игры.\n\n\
                 Проверьте полноту и целостность дампа игры."
                    .to_owned()
            } else if matches!(game_offset, Some(0x223_7178 | 0x223_7320)) {
                "Ассерт игры (0x80000003): отсутствует или повреждён файл appdata0.rpf.\n\n\
                 Убедитесь, что game_scarlett_master.exe находится в той же папке, что и файлы .rpf."
                    .to_owned()
            } else if game_offset == Some(0x221_9650) {
                "Ассерт игры по смещению +0x2219650 (0x80000003 — DLAA / нехватка VRAM).\n\n\
                 Если выбран режим Native/DLAA (особенно на Series S или 8–10 ГБ VRAM), переключите DLSS на Quality или Performance. \
                 Подробности смотрите в crashes.log."
                    .to_owned()
            } else if matches!(game_offset, Some(0x1ce_6e13 | 0x29d_efb1)) {
                "Ассерт игры (0x80000003): повреждён или не полностью скопирован .rpf архив в папке игры.\n\n\
                 Перекопируйте файлы игры и повторите проверку."
                    .to_owned()
            } else if matches!(game_offset, Some(0x221_5c35 | 0x23c_f683)) {
                "Сработал 30-секундный сторожевой таймер зависания (0x80000003).\n\n\
                 Первичная компиляция шейдеров/пайплайнов заняла больше 30 секунд. Просто нажмите «ЗАПУСТИТЬ ИГРУ» ещё раз — \
                 готовые шейдеры уже сохранены в кэше!"
                    .to_owned()
            } else if game_offset == Some(0x4da_6315) || has_packs_rpf_read_failure(&lower) {
                "Игра не смогла прочитать архив packs.rpf (0x80000003).\n\n\
                 Проверьте целостность файлов игры и перекопируйте packs.rpf из исходного дампа, затем повторите запуск."
                    .to_owned()
            } else {
                "Ассерт / точка останова игры (0x80000003).\n\n\
                 Откройте 7952987A\\crashes.log, чтобы увидеть точное смещение +0x..., и проверьте файлы игры кнопкой «Проверить ПК»."
                    .to_owned()
            }
        }
        0xE06D_7363 => diagnose_cpp_exception(kind, crash_tail),
        78 => "Неподдерживаемая видеокарта (код 78).\n\n\
               Видеокарта не поддерживает аппаратную трассировку лучей DirectX 12 (DXR), \
               которая требуется для GTA VI (нужна NVIDIA RTX 20-й серии / AMD RX 6000 или новее)."
            .to_owned(),
        _ if kind == RunKind::Play && has_packs_rpf_read_failure(&lower) => format!(
            "Игра не смогла прочитать архив packs.rpf (код {raw}, {hex:#010x}).\n\n\
             Проверьте целостность файлов игры и перекопируйте packs.rpf из исходного дампа, затем повторите запуск."
        ),
        _ => format!(
            "{} с кодом {raw} ({hex:#010x}).\n\n\
             Проверьте 7952987A\\crashes.log или соберите архив логов (zip).",
            kind.ended()
        ),
    }
}

/// Classifies an unhandled C++ exception (`0xE06D7363`) thrown by the game or
/// a graphics component (driver, D3D12 Agility SDK, Streamline, FrameGen).
pub fn diagnose_cpp_exception(kind: RunKind, crash_tail: &str) -> String {
    let lower = crash_tail.to_ascii_lowercase();
    let thrown = crash_tail
        .lines()
        .find(|l| l.contains("0xe06d7363") || l.contains("0xE06D7363"))
        .and_then(|l| l.split_once("(C++ "))
        .map(|(_, rest)| {
            rest.trim_end_matches(')')
                .trim_end_matches(" thrown")
                .to_owned()
        });
    let said = crash_tail
        .lines()
        .filter_map(|l| l.trim().strip_prefix("title said:"))
        .map(str::trim)
        .find(|l| !l.is_empty());

    let mut message = format!(
        "{} из-за необработанного C++ исключения игры или графического компонента (0xE06D7363)",
        kind.stopped()
    );
    if let Some(said) = said {
        let said: String = said.chars().take(140).collect();
        message.push_str(&format!(": сообщение игры «{said}»"));
    } else if let Some(thrown) = thrown {
        message.push_str(&format!(" ({thrown})"));
    }
    message.push_str(".\n\n");

    let hint = if lower.contains("887a0005")
        || lower.contains("887a0006")
        || lower.contains("887a0007")
    {
        "Произошёл сброс видеодрайвера: примените NVIDIA shader heap (вкладка «Диагностика и ПК» -> 1024/2048 МБ), \
         используйте Series S на 8 ГБ картах и закройте браузеры/оверлеи."
    } else if lower.contains("d3d12 xdxr error") || lower.contains("887e0003") {
        "Ошибка инициализации D3D12 / Agility SDK: проверьте наличие папки D3D12\\D3D12Core.dll рядом с victory.exe, \
         назначьте victory.exe на дискретную GPU в параметрах графики Windows и закройте оверлеи (RivaTuner / MSI Afterburner)."
    } else if lower.contains("8007000e")
        || lower.contains("bad_alloc")
        || lower.contains("out of memory")
    {
        "Нехватка памяти Windows: переведите файл подкачки в режим «Размер по выбору системы» и закройте тяжёлые программы."
    } else if lower.contains("sl.") || lower.contains("nvngx") {
        "Исключение возникло в DLSS / Streamline / Frame Generation: попробуйте отключить Frame Generation \
         (или DLSS Ray Reconstruction) и обновите драйвер NVIDIA."
    } else {
        "Обновите драйвер видеокарты, попробуйте запустить без Frame Generation и повторите запуск. \
         Если ошибка повторяется — соберите архив логов (zip-logs)."
    };
    message.push_str(hint);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breakpoint_hints_require_the_actual_game_fault_site() {
        let diagnose =
            |tail: &str| diagnose_run(RunKind::Play, Some(0x8000_0003_u32 as i32), None, tail);
        let direct = "unhandled exception 0x80000003 at victory-image-test.dll+0x2219650";
        // +0x2219650 was frame 1; the breakpoint itself was at +0x22106e0.
        let frame = "VIctory: unhandled exception 0x80000003 at victory-image-test.dll+0x22106e0\n\
                     #1  victory-image-test.dll+0x2219650\n#2  victory-image-test.dll+0x2237178";
        for tail in [
            frame.to_owned(),
            format!("{direct}\n{frame}"),
            format!("{direct}0"),
            direct.replace("victory-image-test", "other"),
            direct.replace("0x80000003", "0xc0000005"),
            direct.replace("unhandled exception", "first-chance exception"),
        ] {
            let message = diagnose(&tail);
            assert!(
                !message.contains("DLAA") && !message.contains("appdata0"),
                "{message}"
            );
        }
        for header in [
            direct.to_owned(),
            format!("VIctory: {direct}"),
            format!("victory: {direct}"),
            format!("larp: {direct}"),
            direct.replace("victory-image-test.dll", "game_scarlett_master.exe"),
        ] {
            let msg = diagnose(&header);
            assert!(msg.contains("DLAA"), "{msg}");
        }
    }

    #[test]
    fn breakpoint_rvas_match_expected_causes() {
        let diag = |rva: &str| {
            let tail = format!(
                "VIctory: unhandled exception 0x80000003 at victory-image-abc123.dll+{rva}"
            );
            diagnose_run(RunKind::Play, Some(0x8000_0003_u32 as i32), None, &tail)
        };
        assert!(diag("0x3e42541").contains("ttdb_graphics.ttpf"));
        assert!(diag("0x2237178").contains("appdata0.rpf"));
        assert!(diag("0x2237320").contains("appdata0.rpf"));
        assert!(diag("0x2219650").contains("DLAA"));
        assert!(diag("0x1ce6e13").contains(".rpf"));
        assert!(diag("0x29defb1").contains(".rpf"));
        assert!(diag("0x2215c35").contains("30-секундный"));
        assert!(diag("0x23cf683").contains("30-секундный"));
    }

    #[test]
    fn access_violation_classifies_by_module_and_watchdog_without_mfg_hints() {
        let diag = |loc: &str| {
            let tail = format!("VIctory: unhandled exception 0xc0000005 at {loc}");
            diagnose_run(RunKind::Play, Some(0xC000_0005_u32 as i32), None, &tail)
        };
        let nv = diag("nvwgf2umx.dll+0x12345");
        assert!(nv.contains("NVIDIA") && !nv.contains("MFG"));
        let sl = diag("sl.interposer.dll+0xabc");
        assert!(sl.contains("Streamline") && !sl.contains("MFG"));
        let amd = diag("amdxc64.dll+0x400");
        assert!(amd.contains("AMD"));
        let wd = diag("victory-image-deadbeef.dll+0x2215c35");
        assert!(wd.contains("30-секундный"));
        let wd2 = diag("game_scarlett_master.exe+0x23cf683");
        assert!(wd2.contains("30-секундный"));
        let game = diag("victory-image-deadbeef.dll+0x9999");
        assert!(game.contains(".rpf"));
        let generic = diagnose_run(RunKind::Play, Some(0xC000_0005_u32 as i32), None, "");
        assert!(!generic.contains("MFG"));
    }

    #[test]
    fn crash_record_is_scoped_to_this_process_and_launch() {
        let log = format!(
            "unix time 17, process 42\nVIctory: panic on thread \"worker\": os error 1455\n\
             unix time 19, process 42\nVIctory: unhandled exception 0xc000001d at victory.exe+0x28589f\n{}\
             unix time 20, process 142\nVIctory: host GPU failure: device removed\n",
            "  #1  other.dll+0x1\n".repeat(40)
        );
        let record = latest_crash_record(&log, 42, 18).unwrap();
        assert!(record.starts_with("VIctory: unhandled exception"));
        assert!(!record.contains("1455") && !record.contains("device removed"));
        assert_eq!(latest_crash_record(&log, 42, 20), None);
        assert_eq!(latest_crash_record(&log, 2, 18), None);
    }

    #[test]
    fn illegal_instruction_only_reports_a_matching_site() {
        let code = Some(0xC000_001D_u32 as i32);
        let tail = "VIctory: unhandled exception 0xc000001d at victory.exe+0x28589f (code 07 85 e9)";
        let message = diagnose_run(RunKind::Play, code, None, tail);
        assert!(message.contains("(0xC000001D) в victory.exe+0x28589f"), "{message}");
        assert!(!message.contains("07 85"));
        for invalid in [
            String::new(),
            tail.replace("28589f", "xyz"),
            format!("{tail}\nVIctory: unhandled exception 0xc0000005 at other.dll+0x1"),
        ] {
            let text = diagnose_run(RunKind::Shaders, code, None, &invalid);
            assert!(
                text.starts_with("Прогрев шейдеров остановился на недопустимой инструкции процессора (0xC000001D)."),
                "{text}"
            );
            assert!(!text.contains("victory.exe+0x28589f"), "{text}");
        }
    }

    #[test]
    fn gpu_exits_keep_their_code_even_after_a_caught_panic() {
        for code in [0x887A_0005_u32, 0x887A_0006, 0x887A_0007] {
            for kind in [RunKind::Play, RunKind::Shaders] {
                let text =
                    diagnose_run(kind, Some(code as i32), Some("panicked at mips.rs:42"), "");
                assert!(text.contains(&format!("0x{code:08X}")), "{text}");
                assert!(!text.contains("внутренней ошибки VIctory"), "{text}");
            }
        }
    }

    #[test]
    fn fast_fail_needs_evidence_before_identifying_a_cause() {
        let panic = Some("panicked at mips.rs:42");
        let code = Some(0xC000_0409_u32 as i32);
        for exit in [code, Some(101)] {
            let text = diagnose_run(RunKind::Play, exit, panic, "");
            assert!(
                text.contains("внутренней ошибки VIctory") && text.contains("mips.rs:42"),
                "{text}"
            );
            let pagefile = diagnose_run(
                RunKind::Play,
                exit,
                panic,
                "The paging file is too small (os error 1455)",
            );
            assert!(pagefile.contains("os error 1455"), "{pagefile}");
            let memory = diagnose_run(RunKind::Play, exit, panic, "LLVM ERROR: out of memory");
            assert!(memory.contains("LLVM") && !memory.contains("1455"), "{memory}");
            let gpu = diagnose_run(
                RunKind::Play,
                exit,
                panic,
                "VIctory: host GPU failure: device removed",
            );
            assert!(
                gpu.contains("GPU") && !gpu.contains("внутренней ошибки VIctory"),
                "{gpu}"
            );
        }
        let fault = "unhandled exception 0xc0000409 at other.dll+0x1234";
        for text in [
            diagnose_run(RunKind::Play, code, None, ""),
            diagnose_run(RunKind::Play, code, panic, fault),
            diagnose_run(RunKind::Play, Some(0xC000_0005_u32 as i32), panic, ""),
        ] {
            assert!(
                !text.contains("внутренней ошибки VIctory") && !text.contains("VRAM"),
                "{text}"
            );
        }
    }

    #[test]
    fn cpp_exceptions_show_what_was_thrown() {
        let tail = "unhandled exception 0xe06d7363 at KERNELBASE.dll+0xc569a (C++ .J = 0x887e0003 thrown)\n  title said: D3D12 XDXR Error:";
        let message = diagnose_run(RunKind::Play, Some(0xE06D_7363_u32 as i32), None, tail);
        assert!(message.contains("0xE06D7363"), "{message}");
        assert!(message.contains("D3D12 XDXR Error:"), "{message}");
        assert!(message.contains("Agility SDK"), "{message}");
        let empty = diagnose_run(RunKind::Play, Some(0xE06D_7363_u32 as i32), None, "");
        assert!(empty.contains("Обновите драйвер"), "{empty}");
        assert!(!empty.contains("MFG"), "{empty}");
    }

    #[test]
    fn shader_prepare_crashes_and_exit_78_get_dedicated_advice() {
        let shaders = diagnose_run(RunKind::Shaders, Some(0xC000_0005_u32 as i32), None, "");
        assert!(shaders.contains("Прогрев шейдеров"), "{shaders}");
        assert!(!shaders.contains("MFG"), "{shaders}");
        let no_dxr = diagnose_run(RunKind::Play, Some(78), None, "");
        assert!(no_dxr.contains("DXR") && no_dxr.contains("78"), "{no_dxr}");
    }

    #[test]
    fn panics_are_not_reported_as_vram_problems() {
        let text = diagnose_panic(
            RunKind::Shaders,
            Some(101),
            "panicked at crates\\victory-shader\\src\\emit\\bitcode\\opt.rs:4211:27:",
        );
        assert!(text.contains("(0x00000065)"), "{text}");
        assert!(text.contains("opt.rs:4211"), "{text}");
        assert!(!text.contains("VRAM"), "{text}");
    }

    #[test]
    fn packs_rpf_failure_hint_triggers_on_breakpoint_or_repeated_zlib_errors() {
        let bp = Some(0x8000_0003_u32 as i32);
        let site = "VIctory: unhandled exception 0x80000003 at victory-image-0123456789abcdef.dll+0x4da6315";
        let msg = diagnose_run(RunKind::Play, bp, None, site);
        assert!(
            msg.contains("packs.rpf") && msg.contains("перекопируйте"),
            "{msg}"
        );

        // Two unrecovered dstorage zlib failures on packs.rpf with 0x8007000d trigger the hint.
        let zlib_log = "\
            2026-12-13T07:00:01Z WARN victory_hle::modules::dstorage: dstorage: request failed: zlib (invalid block type) options=0x1 archive=\"packs.rpf\" offset=1048576 hr=0x8007000d\n\
            2026-12-13T07:00:02Z WARN victory_hle::modules::dstorage: dstorage: request failed: zlib (invalid block type) options=0x1 archive=\"packs.rpf\" offset=2097152 hr=0x8007000d\n";
        let from_log = diagnose_run(RunKind::Play, bp, None, zlib_log);
        assert!(from_log.contains("packs.rpf"), "{from_log}");

        // A single failure or failures recovered via zlib-rs must not trigger the packs.rpf hint.
        let single_log = "WARN victory_hle::modules::dstorage: dstorage: request failed: zlib (bad) options=0x1 archive=\"packs.rpf\" offset=1048576 hr=0x8007000d\n";
        assert!(!diagnose_run(RunKind::Play, bp, None, single_log).contains("packs.rpf"));

        let recovered_log = format!(
            "{zlib_log}WARN victory_hle::modules::dstorage::inflate_cache: dstorage: retried archive read with zlib-rs archive=\"packs.rpf\" offset=1048576 recovered=true\n"
        );
        assert!(!diagnose_run(RunKind::Play, bp, None, &recovered_log).contains("packs.rpf"));

        // Windows commit-limit / OOM always takes precedence over the packs.rpf hint.
        let commit_and_bp = format!("VIctory: windows commit limit reached\n{site}");
        let commit_msg = diagnose_run(RunKind::Play, bp, None, &commit_and_bp);
        assert!(commit_msg.contains("1455") && !commit_msg.contains("packs.rpf"), "{commit_msg}");

        let oom_and_bp = format!("LLVM ERROR: out of memory\n{site}");
        let oom_msg = diagnose_run(RunKind::Play, bp, None, &oom_and_bp);
        assert!(oom_msg.contains("LLVM") && !oom_msg.contains("packs.rpf"), "{oom_msg}");
    }
}
