//! Process launching helpers: game execution, shader pre-warming, and
//! Streamline/DLSS hardware check (`upscaler-check`).

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::config::{LauncherConfig, find_game_exe, find_victory_exe};

#[cfg(windows)]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Applies a clean `VICTORY_*` environment (removing inherited `VICTORY_*`
/// variables first so stale shell state cannot leak into the child).
fn apply_clean_env(cmd: &mut Command, vars: &BTreeMap<String, String>) {
    for (k, _) in std::env::vars() {
        if k.to_ascii_uppercase().starts_with("VICTORY_") {
            cmd.env_remove(&k);
        }
    }
    for (k, v) in vars {
        cmd.env(k, v);
    }
}

/// Launches the game through `victory.exe`, always running shader pre-warming
/// (`victory.exe shaders`) automatically beforehand with the active translation
/// switches (`VICTORY_EARLY_DEPTH`, `VICTORY_CACHE_DIR`) so gameplay never
/// stalls on cold shader translation.
pub fn launch_game(cfg: &LauncherConfig, launcher_dir: &Path) -> Result<String, String> {
    let victory_exe = find_victory_exe(launcher_dir).ok_or_else(|| {
        format!(
            "Не найден victory-3d-rtx-pareto-residency.exe или victory.exe рядом с лаунчером ({})",
            launcher_dir.display()
        )
    })?;
    let game_dir = PathBuf::from(cfg.game_dir.trim());
    let game_exe = find_game_exe(&game_dir).ok_or_else(|| {
        format!(
            "В папке \"{}\" не найден исполняемый файл игры (game_scarlett_master.exe).",
            game_dir.display()
        )
    })?;

    let env = cfg.build_env(launcher_dir);
    let work_dir = victory_exe.parent().unwrap_or(launcher_dir);

    {
        let mut warm = Command::new(&victory_exe);
        warm.current_dir(work_dir)
            .arg("shaders")
            .arg(game_exe.parent().unwrap_or(&game_dir));
        let mut warm_env = env.clone();
        warm_env
            .entry("VICTORY_HOST_WAVE".to_owned())
            .or_insert_with(|| "32".to_owned());
        apply_clean_env(&mut warm, &warm_env);
        #[cfg(windows)]
        warm.creation_flags(CREATE_NEW_CONSOLE);
        let status = warm
            .status()
            .map_err(|e| format!("Не удалось запустить прогрев шейдеров: {e}"))?;
        if !status.success() {
            return Err(format!(
                "Прогрев шейдеров завершился с кодом {:?}",
                status.code()
            ));
        }
    }

    let mut cmd = Command::new(&victory_exe);
    cmd.current_dir(work_dir)
        .arg("run")
        .arg(&game_exe)
        .arg("--execute")
        .arg("--console")
        .arg(cfg.console.cli_arg());
    apply_clean_env(&mut cmd, &env);

    if cfg.profile_log {
        let log_path = work_dir.join("last-run-prof-rt.log");
        let log_file = File::create(&log_path)
            .map_err(|e| format!("Не удалось создать лог {}: {e}", log_path.display()))?;
        let log_err = log_file
            .try_clone()
            .map_err(|e| format!("Не удалось открыть поток stderr для лога: {e}"))?;
        cmd.stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err));
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let child = cmd
            .spawn()
            .map_err(|e| format!("Не удалось запустить {}: {e}", victory_exe.display()))?;
        Ok(format!(
            "Игра запущена (PID {}). Лог: {}",
            child.id(),
            log_path.display()
        ))
    } else {
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NEW_CONSOLE);
        let child = cmd
            .spawn()
            .map_err(|e| format!("Не удалось запустить {}: {e}", victory_exe.display()))?;
        Ok(format!("Игра запущена (PID {}).", child.id()))
    }
}

/// Runs `victory.exe zip-logs <launcher dir>`: bundles the logs and settings
/// beside the launcher into one redacted `.zip`; returns the archive's path.
pub fn run_zip_logs(launcher_dir: &Path) -> Result<String, String> {
    let victory_exe = find_victory_exe(launcher_dir).ok_or_else(|| {
        format!(
            "Не найден victory.exe рядом с лаунчером ({})",
            launcher_dir.display()
        )
    })?;
    let mut cmd = Command::new(&victory_exe);
    cmd.current_dir(launcher_dir).arg("zip-logs").arg(launcher_dir);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd
        .output()
        .map_err(|e| format!("Не удалось запустить {}: {e}", victory_exe.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let archive = text
        .lines()
        .find(|line| line.trim_end().ends_with(".zip"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !out.status.success() || archive.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "zip-logs завершился с кодом {:?}: {}",
            out.status.code(),
            err.trim()
        ));
    }
    Ok(format!("Логи собраны: {archive}"))
}

/// Runs `victory.exe upscaler-check --device --present` in a persistent console
/// window so the user can verify NVIDIA Streamline / DLSS / FrameGen status.
pub fn run_upscaler_check(cfg: &LauncherConfig, launcher_dir: &Path) -> Result<String, String> {
    let victory_exe = find_victory_exe(launcher_dir).ok_or_else(|| {
        "Не найден victory-3d-rtx-pareto-residency.exe или victory.exe.".to_owned()
    })?;
    let work_dir = victory_exe.parent().unwrap_or(launcher_dir);
    let mut env = cfg.build_env(launcher_dir);
    // Ensure check probes both DLSS and FrameGen regardless of current toggles.
    env.insert("VICTORY_DLSS".into(), "1".into());
    env.insert("VICTORY_FRAMEGEN".into(), "1".into());

    let output_size = cfg.resolution.output_size();
    let command_line = format!(
        "title VIctory - Проверка DLSS и Frame Generation && \"{}\" upscaler-check --output {} --device --present && echo. && pause",
        victory_exe.display(),
        output_size
    );
    let mut cmd = Command::new("cmd.exe");
    cmd.current_dir(work_dir).args(["/C", &command_line]);
    apply_clean_env(&mut cmd, &env);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NEW_CONSOLE);
    cmd.spawn()
        .map_err(|e| format!("Не удалось запустить проверку DLSS: {e}"))?;
    Ok("Открыто окно проверки NVIDIA Streamline / DLSS / FrameGen.".to_owned())
}

/// What the launcher asks `victory nv-profile` to do (plan N17). Showing the
/// current shader heap needs no Administrator; applying a size or removing the
/// profile writes driver settings and is launched elevated (`runas`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvProfileAction {
    Show,
    Apply(u32),
    Remove,
}

impl NvProfileAction {
    fn args(self) -> String {
        match self {
            Self::Show => "nv-profile".to_owned(),
            Self::Apply(mb) => format!("nv-profile --mb {mb}"),
            Self::Remove => "nv-profile --remove".to_owned(),
        }
    }

    fn needs_admin(self) -> bool {
        !matches!(self, Self::Show)
    }
}

/// Console command line for `victory nv-profile`; `pause` runs even when the
/// command fails so its error text stays readable in the window.
fn nv_profile_console_line(victory_exe: &Path, action: NvProfileAction) -> String {
    format!(
        "\"{}\" {} & echo. & pause",
        victory_exe.display(),
        action.args()
    )
}

/// Runs `victory.exe nv-profile` in a persistent console window (plan N17).
/// `Show` runs as the current user; `Apply`/`Remove` request elevation.
pub fn run_nv_profile(
    cfg: &LauncherConfig,
    launcher_dir: &Path,
    action: NvProfileAction,
) -> Result<String, String> {
    let victory_exe = find_victory_exe(launcher_dir).ok_or_else(|| {
        "Не найден victory-3d-rtx-pareto-residency.exe или victory.exe.".to_owned()
    })?;
    let work_dir = victory_exe.parent().unwrap_or(launcher_dir);
    let line = nv_profile_console_line(&victory_exe, action);
    if action.needs_admin() {
        return run_nv_profile_elevated(&line, work_dir);
    }
    let env = cfg.build_env(launcher_dir);
    let mut cmd = Command::new("cmd.exe");
    cmd.current_dir(work_dir).args(["/C", &line]);
    apply_clean_env(&mut cmd, &env);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NEW_CONSOLE);
    cmd.spawn()
        .map_err(|e| format!("Не удалось запустить nv-profile: {e}"))?;
    Ok("Открыто окно nv-profile (текущее значение NVIDIA shader heap).".to_owned())
}

#[cfg(windows)]
fn run_nv_profile_elevated(line: &str, work_dir: &Path) -> Result<String, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(Some(0))
            .collect()
    }

    let verb = wide("runas");
    let file = wide("cmd.exe");
    // `cmd /C` strips the outer quotes; the inner quotes around the exe path stay.
    let params = wide(&format!("/C \"{line}\""));
    let dir = wide(&work_dir.to_string_lossy());
    // SAFETY: all strings are null-terminated UTF-16 buffers kept alive for the call.
    let rc = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            dir.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    if rc as isize <= 32 {
        return Err(format!(
            "Не удалось запустить nv-profile с правами администратора (код {}). Повышение прав могло быть отменено.",
            rc as isize
        ));
    }
    Ok("Открыто окно nv-profile с запросом прав администратора.".to_owned())
}

#[cfg(not(windows))]
fn run_nv_profile_elevated(_line: &str, _work_dir: &Path) -> Result<String, String> {
    Err("nv-profile доступен только на Windows.".to_owned())
}

/// Summary returned by `victory.exe caches [--delete]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheCleanReport {
    pub current_stamp: String,
    pub total_bytes: u64,
    pub total_count: usize,
    pub deleted_bytes: u64,
    pub deleted_count: usize,
}

fn parse_caches_output(stdout: &str) -> CacheCleanReport {
    let mut report = CacheCleanReport::default();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("current") => {
                if let Some(stamp) = parts.next() {
                    report.current_stamp = stamp.to_owned();
                }
            }
            Some("total") => {
                if let (Some(b), Some(c)) = (parts.next(), parts.next()) {
                    report.total_bytes = b.parse().unwrap_or(0);
                    report.total_count = c.parse().unwrap_or(0);
                }
            }
            Some("deleted") => {
                if let (Some(b), Some(c)) = (parts.next(), parts.next()) {
                    report.deleted_bytes = b.parse().unwrap_or(0);
                    report.deleted_count = c.parse().unwrap_or(0);
                }
            }
            _ => {}
        }
    }
    report
}

/// Inspects or deletes stale shader cache folders from other translator builds
/// (`victory.exe caches [--delete]`). Active build cache, pipelines, patched
/// images, and save data are never touched.
pub fn run_caches_command(
    cfg: &LauncherConfig,
    launcher_dir: &Path,
    delete: bool,
) -> Result<CacheCleanReport, String> {
    let victory_exe = find_victory_exe(launcher_dir).ok_or_else(|| {
        "Не найден victory-3d-rtx-pareto-residency.exe или victory.exe.".to_owned()
    })?;
    let work_dir = victory_exe.parent().unwrap_or(launcher_dir);
    let env = cfg.build_env(launcher_dir);
    let mut cmd = Command::new(&victory_exe);
    cmd.current_dir(work_dir).arg("caches");
    if delete {
        cmd.arg("--delete");
    }
    apply_clean_env(&mut cmd, &env);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let output = cmd
        .output()
        .map_err(|e| format!("Не удалось выполнить команду caches: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Команда caches завершилась с ошибкой ({:?}): {}",
            output.status.code(),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_caches_output(&stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_caches_output_with_tracing_lines() {
        let sample = "\
2026-12-09T07:27:56.220580Z  INFO victory_hle::modules::xmem: address space below 4 GiB kept\n\
current t-a42ba4728dacddc4\n\
other 4398721 00\n\
other 5430284 01\n\
total 979147173 256\n\
deleted 979147173 256\n";
        let r = parse_caches_output(sample);
        assert_eq!(r.current_stamp, "t-a42ba4728dacddc4");
        assert_eq!(r.total_bytes, 979_147_173);
        assert_eq!(r.total_count, 256);
        assert_eq!(r.deleted_bytes, 979_147_173);
        assert_eq!(r.deleted_count, 256);
    }

    #[test]
    fn nv_profile_actions_build_expected_command_lines() {
        let exe = Path::new(r"C:\game dir\victory.exe");
        assert_eq!(
            nv_profile_console_line(exe, NvProfileAction::Show),
            "\"C:\\game dir\\victory.exe\" nv-profile & echo. & pause"
        );
        assert!(
            nv_profile_console_line(exe, NvProfileAction::Apply(1024))
                .contains("nv-profile --mb 1024 & echo. & pause")
        );
        assert!(
            nv_profile_console_line(exe, NvProfileAction::Apply(2048))
                .contains("nv-profile --mb 2048 & echo. & pause")
        );
        assert!(
            nv_profile_console_line(exe, NvProfileAction::Remove)
                .contains("nv-profile --remove & echo. & pause")
        );
        assert!(!NvProfileAction::Show.needs_admin());
        assert!(NvProfileAction::Apply(1024).needs_admin());
        assert!(NvProfileAction::Apply(2048).needs_admin());
        assert!(NvProfileAction::Remove.needs_admin());
    }
}
