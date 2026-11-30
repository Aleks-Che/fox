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

/// Launches the game through `victory.exe`. If the shader cache is empty,
/// runs `victory.exe shaders` first (with `VICTORY_EARLY_DEPTH` applied) in a
/// visible console window and waits for it to finish.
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

    if cfg.needs_shader_prewarm() {
        let mut warm = Command::new(&victory_exe);
        warm.current_dir(work_dir)
            .arg("shaders")
            .arg(game_exe.parent().unwrap_or(&game_dir));
        apply_clean_env(&mut warm, &env);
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

/// Runs `victory.exe shaders "<game_dir>"` in a console window with the current
/// `VICTORY_EARLY_DEPTH` and `VICTORY_CACHE_DIR` settings.
pub fn run_shader_prewarm(cfg: &LauncherConfig, launcher_dir: &Path) -> Result<String, String> {
    let victory_exe = find_victory_exe(launcher_dir).ok_or_else(|| {
        "Не найден victory-3d-rtx-pareto-residency.exe или victory.exe.".to_owned()
    })?;
    let game_dir = PathBuf::from(cfg.game_dir.trim());
    let game_exe = find_game_exe(&game_dir).ok_or_else(|| {
        format!(
            "В папке \"{}\" не найден исполняемый файл игры.",
            game_dir.display()
        )
    })?;
    let scan_dir = game_exe.parent().unwrap_or(&game_dir);
    let work_dir = victory_exe.parent().unwrap_or(launcher_dir);
    let env = cfg.build_env(launcher_dir);

    let command_line = format!(
        "title VIctory - Прогрев кеша шейдеров && \"{}\" shaders \"{}\" && echo. && pause",
        victory_exe.display(),
        scan_dir.display()
    );
    let mut cmd = Command::new("cmd.exe");
    cmd.current_dir(work_dir).args(["/C", &command_line]);
    apply_clean_env(&mut cmd, &env);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NEW_CONSOLE);
    cmd.spawn()
        .map_err(|e| format!("Не удалось запустить прогрев шейдеров: {e}"))?;
    Ok("Запущен прогрев шейдеров в отдельном окне.".to_owned())
}
