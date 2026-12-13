//! `victory`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

#[cfg(windows)]
mod agility;
mod advisor;
#[cfg(windows)]
mod caches;
mod census;
mod inspect;
#[cfg(windows)]
mod nvprofile;
#[cfg(all(windows, feature = "diagnostics"))]
mod replay;
mod run;
mod safe_mode;
mod shader;
mod startup_report;
#[cfg(windows)]
mod tdr_cmd;
mod translate;
#[cfg(windows)]
mod warm;
#[cfg(windows)]
mod weather;
mod ziplogs;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

// On Windows, `victory-gpu` installs the single global allocator (`heap::Heap`,
// mimalloc with `VICTORY_ALLOCATOR=system` fallback; wrapped by `copystat` in
// diagnostics builds). Non-Windows targets keep mimalloc here.
#[cfg(not(windows))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(
    name = "victory",
    version = concat!(env!("VICTORY_VERSION"), " (", env!("VICTORY_GIT_COMMIT"), ", ", env!("VICTORY_GIT_DATE"), ")"),
    about = "Run an Xbox Series title natively on Windows"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the configured
    /// game and test-title directories.
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found.
        #[arg(long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`VICTORY_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// Worker threads (default: every logical core).
        #[arg(long)]
        jobs: Option<usize>,
        /// Warm the run's shader cache: a file of shader hashes (the 16
        /// hex digits a run's log names a shader by, anywhere in a line);
        /// the containers with those hashes are translated into the
        /// cache and nothing else is done. Set `VICTORY_HOST_WAVE` and
        /// `VICTORY_VIEW_LIMIT` to what the run's log says of the host.
        #[arg(long)]
        warm: Option<PathBuf>,
    },
    /// Translate every shader found (as `translate` finds them) into the
    /// shader cache, so that no run has to: a few minutes, once per change
    /// of the translator.
    Shaders {
        paths: Vec<PathBuf>,
        /// Worker threads (default: every logical core).
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Make the host pipelines of every pipeline the title ever created
    /// (runs with `VICTORY_PIPELINE_BOOK=1` write them down), so that the
    /// driver's cache on disk has them before a run needs one: once per change
    /// of the translator or the driver. Goes on where it was stopped.
    #[cfg(windows)]
    Warm {
        /// Pipelines made at once (default: two thirds of the logical cores),
        /// in at most 8 processes (`VICTORY_WARM_PROCESSES`).
        #[arg(long)]
        jobs: Option<usize>,
        /// At most this many pipelines.
        #[arg(long)]
        limit: Option<usize>,
        /// Those made before too.
        #[arg(long)]
        again: bool,
        /// Only the pipelines earlier runs drew with.
        #[arg(long)]
        used: bool,
        /// (What the processes it starts are given.)
        #[arg(long, hide = true)]
        these: Option<String>,
        /// (The threads such a process makes them on.)
        #[arg(long, hide = true)]
        threads: Option<usize>,
    },
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory). Defaults to
        /// Series X (or Series S in Safe Mode).
        #[arg(long, value_enum)]
        console: Option<Console>,
        /// Crash recovery: no mods, no frame generation, windowed, a separate
        /// pipeline cache, and Series S memory profile. Also `VICTORY_SAFE_MODE=1`.
        #[arg(long)]
        safe: bool,
        /// `--safe` plus DLSS/FSR upscaling off. Also `VICTORY_SAFE_STRICT=1`.
        #[arg(long)]
        safe_strict: bool,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Run a captured frame's GPU work again (diagnostics builds; see
    /// docs/replay.md).
    #[cfg(all(windows, feature = "diagnostics"))]
    Replay(replay::Replay),
    /// Show the resolved configuration and check it.
    Config,
    /// Shader translations of other builds in the cache folder: listed with
    /// their size, and with --delete removed. This build's cache, pipelines,
    /// patched images and the data folder (saves) are never touched.
    #[cfg(windows)]
    Caches {
        /// Remove them (without it, only list them).
        #[arg(long)]
        delete: bool,
    },
    /// Bundle the latest logs and settings into one `.zip` for a bug report,
    /// with profile paths redacted. Nothing is uploaded; the archive is
    /// written where you say (beside victory.exe by default).
    ZipLogs {
        /// Where to write the archive.
        out: Option<PathBuf>,
        /// The active play log when the launcher writes it outside the package.
        #[arg(long, value_name = "PATH")]
        play_log: Option<PathBuf>,
    },
    /// Report startup timings from the latest runtime or launcher log without
    /// starting the game.
    StartupReport {
        /// Use a specific log instead of looking beside victory.exe or in logs/.
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
    },
    /// Show or set Windows' GPU timeout (`TdrDelay`, `TdrDdiDelay`) so slow
    /// frames are not reset as a hung GPU. Setting needs Administrator and a
    /// restart of Windows.
    #[cfg(windows)]
    Tdr {
        /// Seconds the GPU may take before Windows resets it (5 to 60). Only
        /// raises: a value already at or above it is kept.
        #[arg(long, value_name = "SECONDS")]
        delay: Option<u32>,
        /// Delete both values, back to Windows' defaults.
        #[arg(long, conflicts_with = "delay")]
        reset: bool,
    },
    /// Probe NVIDIA Streamline (DLSS Super Resolution and Frame Generation).
    /// With --device, makes the host device and runs DLSS once on stand-in
    /// textures; with --present too, three seconds of presents with frame
    /// generation in a window of ours.
    #[cfg(windows)]
    UpscalerCheck {
        /// The output size, `<width>x<height>`.
        #[arg(long, default_value = "2560x1440")]
        output: String,
        /// Make the host device and run DLSS on it.
        #[arg(long)]
        device: bool,
        /// Present for three seconds with frame generation (with --device).
        #[arg(long)]
        present: bool,
    },
    /// Inspect or set NVIDIA's shader heap (driver setting `0x001ABC0F`) to
    /// 1024 or 2048 MiB: the first recommended fix for `0x887A0005` Device
    /// Lost crashes after the loading screen on NVIDIA. Without arguments,
    /// only shows the current value (no Administrator needed).
    #[cfg(windows)]
    #[command(visible_alias = "nvprofile")]
    NvProfile {
        /// Set the shader heap to 1024 or 2048 MiB (requires Administrator).
        #[arg(long, value_name = "MB")]
        mb: Option<u32>,
        /// Remove the "VIctory (shader heap)" profile (requires Administrator).
        #[arg(long, conflicts_with_all = ["mb", "exes", "check"])]
        remove: bool,
        /// Check whether the NVIDIA shader heap is already >= 1024 MiB without
        /// Administrator rights (exit codes: 0 ok, 2 needs setup, 3 non-NVIDIA,
        /// 1 error).
        #[arg(long, conflicts_with_all = ["mb", "remove"])]
        check: bool,
        /// Extra executable names to include alongside `victory.exe`.
        #[arg(long = "exe", value_name = "EXE")]
        exes: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

fn main() -> Result<()> {
    // Before anything triggers delay-loaded `d3d12.dll`: probe `D3D12\D3D12Core.dll`
    // vs `System32\D3D12Core.dll` and write `D3D12SDKVersion` (agility.rs).
    #[cfg(windows)]
    agility::init();
    // Reserve upload address space below 2^37 before other allocations.
    #[cfg(windows)]
    victory_hle::reserve_upload_space();
    victory_core::logging::init("info");
    // Reserve title spare VA (8 GiB >4G + 512 MiB <4G) before large allocations.
    #[cfg(windows)]
    victory_hle::modules::xmem::reserve_title_spare();
    // The audio recorder `run` starts for `VICTORY_AUDIO_CAPTURE`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if victory_hle::modules::audio::capture::child() {
        return Ok(());
    }
    let cli = Cli::parse();
    match cli.command {
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
        } => shader::run(paths, verbose || disasm, disasm),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
            warm,
        } => {
            // `VICTORY_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            if let Some(n) = std::env::var("VICTORY_VIEW_LIMIT").ok().and_then(|v| v.parse().ok()) {
                victory_shader::emit::set_view_heap_limit(n);
            }
            // `VICTORY_HOST_WAVE=32`: translate as for a GPU whose waves are at most 32 lanes
            if let Some(n) = std::env::var("VICTORY_HOST_WAVE").ok().and_then(|v| v.parse().ok()) {
                victory_shader::emit::set_host_max_wave(n);
            }
            if let Some(file) = warm {
                return translate::warm(paths, &file, jobs);
            }
            translate::run(paths, validate, pipelines, list, jobs)
        }
        Command::Shaders { paths, jobs } => {
            if let Some(n) = std::env::var("VICTORY_VIEW_LIMIT").ok().and_then(|v| v.parse().ok()) {
                victory_shader::emit::set_view_heap_limit(n);
            }
            if let Some(n) = std::env::var("VICTORY_HOST_WAVE").ok().and_then(|v| v.parse().ok()) {
                victory_shader::emit::set_host_max_wave(n);
            }
            translate::precompile(paths, jobs)
        }
        #[cfg(windows)]
        Command::Warm {
            jobs,
            limit,
            again,
            used,
            these,
            threads,
        } => warm::run(jobs, limit, again, used, these, threads),
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            safe,
            safe_strict,
            title_args,
        } => {
            victory_hle::runtime::set_title_args(title_args);
            let cache_dir = victory_core::Config::load()?.cache_dir;
            #[cfg(windows)]
            let marker_target = run::title_executable(&exe).unwrap_or_else(|_| exe.clone());
            #[cfg(not(windows))]
            let marker_target = exe.clone();
            let marker = execute
                .then(|| safe_mode::CrashMarker::new(&cache_dir, &marker_target))
                .flatten();
            let previous_crash = marker
                .as_ref()
                .is_some_and(safe_mode::CrashMarker::take_previous);
            let (env_safe, env_strict) = safe_mode::from_env();
            let safe_requested = safe || safe_strict || env_safe || env_strict || previous_crash;
            let strict_requested = safe_strict || env_strict;
            let console = if safe_requested {
                let mut plan = safe_mode::plan(
                    safe_requested,
                    strict_requested,
                    &cache_dir,
                    safe_mode::Given { console },
                );
                if previous_crash {
                    plan = plan.from_previous_crash();
                }
                safe_mode::apply(&plan);
                plan.console.unwrap_or(Console::SeriesX)
            } else {
                console.unwrap_or(Console::SeriesX)
            };
            if execute {
                #[cfg(windows)]
                advisor::check(nvprofile::current_heap_mb());
                #[cfg(not(windows))]
                advisor::check(None);
                load_mods();
            }
            if let Some(marker) = &marker {
                marker.arm_for_run();
            }
            let result = run::run(&exe, unimplemented, strict, execute, console);
            if let Some(marker) = &marker {
                marker.clear();
            }
            result
        }
        #[cfg(all(windows, feature = "diagnostics"))]
        Command::Replay(options) => replay::run(options),
        Command::Config => show_config(),
        #[cfg(windows)]
        Command::Caches { delete } => caches::run(delete),
        Command::ZipLogs { out, play_log } => ziplogs::run(out, play_log),
        Command::StartupReport { log } => startup_report::run(log),
        #[cfg(windows)]
        Command::Tdr { delay, reset } => tdr_cmd::command(delay, reset),
        #[cfg(windows)]
        Command::UpscalerCheck {
            output,
            device,
            present,
        } => {
            let size = output
                .split_once(['x', 'X'])
                .and_then(|(w, h)| Some([w.trim().parse().ok()?, h.trim().parse().ok()?]))
                .ok_or_else(|| anyhow::anyhow!("--output {output}: not <width>x<height>"))?;
            for line in victory_hle::streamline::check(size, device || present, present) {
                println!("{line}");
            }
            Ok(())
        }
        #[cfg(windows)]
        Command::NvProfile {
            mb,
            remove,
            check,
            exes,
        } => {
            let names = nvprofile::exe_names(Some(&nvprofile::own_name()), &exes);
            if check {
                std::process::exit(nvprofile::check(&names));
            } else if remove {
                nvprofile::remove()
            } else if let Some(mb) = mb {
                nvprofile::install(mb, &names)
            } else {
                nvprofile::status(&names)
            }
        }
    }
}

fn show_config() -> Result<()> {
    let cfg = victory_core::Config::load()?;
    let status = |p: &Option<PathBuf>| match p {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    println!(
        "config file : {}",
        cfg.source
            .as_ref()
            .map_or("(none)".into(), |p| p.display().to_string())
    );
    println!("game_dir    : {}", status(&cfg.game_dir));
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    for t in &cfg.test_titles {
        println!("test_title  : {}", status(&Some(t.clone())));
    }
    for p in cfg
        .game_dir
        .iter()
        .chain(&cfg.test_titles)
        .chain([&cfg.cache_dir, &cfg.data_dir])
    {
        if let Err(e) = victory_core::ensure_outside_repo(p) {
            println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

/// Paths given on the command line, or the configured game + test titles.
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let cfg = victory_core::Config::load()?;
    let all: Vec<PathBuf> = cfg.game_dir.into_iter().chain(cfg.test_titles).collect();
    anyhow::ensure!(
        !all.is_empty(),
        "no paths given and none configured (see victory.example.toml)"
    );
    Ok(all)
}

/// Loads every DLL of `%LOCALAPPDATA%\victory\mods`, sorted by name, before
/// the title runs: a clean opt-in mod loader with no system DLL impersonation.
/// Each DLL is logged whether it loaded or not; a failed load is non-fatal.
#[cfg(windows)]
fn load_mods() {
    use std::os::windows::ffi::OsStrExt;
    // Kill-switch: load no third-party DLLs at all (`VICTORY_NO_MODS=1`).
    if std::env::var("VICTORY_NO_MODS").is_ok_and(|v| v.trim() == "1") {
        return;
    }
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut core::ffi::c_void;
    }
    let Some(dir) = std::env::var_os("LOCALAPPDATA")
        .map(|d| std::path::PathBuf::from(d).join("victory").join("mods"))
    else {
        return;
    };
    let Ok(listed) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut dlls: Vec<std::path::PathBuf> = listed
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        })
        .collect();
    dlls.sort();
    for dll in dlls {
        let wide: Vec<u16> = dll.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        if unsafe { LoadLibraryW(wide.as_ptr()) }.is_null() {
            println!("Mod {} did not load: running without it.", dll.display());
        } else {
            println!("Mod {} loaded.", dll.display());
        }
    }
}

#[cfg(not(windows))]
fn load_mods() {}

#[cfg(test)]
mod cli_tests {
    use std::path::Path;

    use super::*;

    #[cfg(windows)]
    #[test]
    fn nvprofile_alias_matches_nv_profile_subcommand() {
        for sub in ["nv-profile", "nvprofile"] {
            let cli = Cli::try_parse_from(["victory", sub, "--check"]).expect(sub);
            assert!(matches!(
                cli.command,
                Command::NvProfile {
                    check: true,
                    mb: None,
                    remove: false,
                    ..
                }
            ));
        }
    }

    #[cfg(windows)]
    #[test]
    fn tdr_subcommand_parses_status_delay_and_reset() {
        assert!(matches!(
            Cli::try_parse_from(["victory", "tdr"]).unwrap().command,
            Command::Tdr {
                delay: None,
                reset: false
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["victory", "tdr", "--delay", "10"])
                .unwrap()
                .command,
            Command::Tdr {
                delay: Some(10),
                reset: false
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["victory", "tdr", "--reset"])
                .unwrap()
                .command,
            Command::Tdr {
                delay: None,
                reset: true
            }
        ));
        assert!(Cli::try_parse_from(["victory", "tdr", "--delay", "10", "--reset"]).is_err());
    }

    #[test]
    fn run_parses_safe_flags_and_optional_console() {
        let cli = Cli::try_parse_from(["victory", "run", "game.exe", "--execute", "--safe"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run {
                execute: true,
                safe: true,
                safe_strict: false,
                console: None,
                ..
            }
        ));
        let strict_cli = Cli::try_parse_from([
            "victory",
            "run",
            "game.exe",
            "--execute",
            "--safe-strict",
            "--console",
            "series-x",
        ])
        .unwrap();
        assert!(matches!(
            strict_cli.command,
            Command::Run {
                execute: true,
                safe: false,
                safe_strict: true,
                console: Some(Console::SeriesX),
                ..
            }
        ));
    }

    #[test]
    fn startup_report_and_zip_logs_play_log_parse() {
        let sr = Cli::try_parse_from(["victory", "startup-report", "--log", "my.log"]).unwrap();
        assert!(matches!(
            sr.command,
            Command::StartupReport { log: Some(ref p) } if p == Path::new("my.log")
        ));
        let zl = Cli::try_parse_from([
            "victory",
            "zip-logs",
            "out-dir",
            "--play-log",
            "logs/play.log",
        ])
        .unwrap();
        assert!(matches!(
            zl.command,
            Command::ZipLogs {
                out: Some(ref out),
                play_log: Some(ref play),
            } if out == Path::new("out-dir") && play == Path::new("logs/play.log")
        ));
    }
}
