//! Safe Mode for `victory run` (`--safe`, `--safe-strict`, `VICTORY_SAFE_MODE=1`,
//! `VICTORY_SAFE_STRICT=1`): a start with the optional pieces that are the
//! usual suspects in a crash loop turned off, so a title that crashed with
//! them can be told from one that cannot start here at all.
//!
//! Ported from `larp-main` (`apps/larp/src/safe_mode.rs`, GPL-3.0-or-later),
//! adapted for VIctory's environment variables and omitting third-party DLL
//! hijacking switches per project policy.
//!
//! [`plan`] is pure: it decides the overrides and console profile from what
//! was asked and what the command line already gave, so every choice is
//! testable without touching the process's environment. [`apply`] puts the
//! overrides in place before the advisor, mods, or the title reads the
//! environment, and prints the banner to stdout and the log.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::Console;

/// One environment variable Safe Mode sets, its value and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Override {
    pub var: &'static str,
    pub value: String,
    pub why: &'static str,
}

/// What the command line already chose. Safe Mode keeps these; env
/// overrides are its point, but arguments are the user's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Given {
    pub console: Option<Console>,
}

/// What a Safe Mode start does, decided without reading or writing the
/// environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub safe: bool,
    pub strict: bool,
    pub console: Option<Console>,
    /// The variables [`apply`] sets, in the order the banner lists them.
    pub overrides: Vec<Override>,
    /// What Safe Mode leaves alone, with the reason it cannot be applied
    /// early enough.
    pub left_alone: Vec<(&'static str, &'static str)>,
    /// The command line's choices, for the banner's "the command line's".
    pub given: Given,
    /// Safe Mode is on because the previous run of this executable did not
    /// exit cleanly (the crash marker in the cache).
    pub from_previous_crash: bool,
}

impl Plan {
    /// Says the run is safe because the previous run left a crash marker.
    pub fn from_previous_crash(mut self) -> Self {
        self.from_previous_crash = true;
        self
    }
}

/// `VICTORY_SAFE_MODE` and `VICTORY_SAFE_STRICT` as booleans: `1`, `true`,
/// `on` or `yes`, in any case and with surrounding whitespace. A strict value
/// also asks for the safe one.
pub fn env_flags(safe: Option<&str>, strict: Option<&str>) -> (bool, bool) {
    let strict = is_on(strict);
    (is_on(safe) || strict, strict)
}

/// [`env_flags`] from the process's environment.
pub fn from_env() -> (bool, bool) {
    env_flags(
        std::env::var("VICTORY_SAFE_MODE").ok().as_deref(),
        std::env::var("VICTORY_SAFE_STRICT").ok().as_deref(),
    )
}

fn is_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    })
}

/// The folder Safe Mode keeps compiled pipelines in, beside the normal
/// one: a cache left over from a non-safe run (or a corrupt one) is not
/// read.
pub fn pipelines_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("safe-pipelines")
}

/// The crash marker's file name in the cache.
const MARKER_FILE: &str = "safe-mode.marker";
const MARKER_HEADER: &str = "victory-safe-mode-marker=1";

/// The identity of the executable a crash marker belongs to: its path, size
/// and modification time. An update that changes any of them makes an older
/// marker stale, so a fixed title is not forced into Safe Mode by a marker
/// from before the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executable {
    pub path: PathBuf,
    pub size: u64,
    /// Nanoseconds since the Unix epoch, when the filesystem gives one.
    pub modified: Option<u128>,
}

impl Executable {
    /// The identity of `exe` now, with its path made absolute and resolved
    /// where the filesystem allows it.
    pub fn of(exe: &Path) -> std::io::Result<Self> {
        let path = std::fs::canonicalize(exe)
            .or_else(|_| std::path::absolute(exe))
            .unwrap_or_else(|_| exe.to_path_buf());
        let metadata = std::fs::metadata(&path)?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|age| age.as_nanos());
        Ok(Self {
            path,
            size: metadata.len(),
            modified,
        })
    }
}

/// The marker's text: a format line, then the executable identity, one
/// key per line. `None` for a path this format cannot carry.
fn marker_text(exe: &Executable) -> Option<String> {
    let path = exe.path.to_str()?;
    if path.contains(['\n', '\r']) {
        return None;
    }
    let modified = exe
        .modified
        .map_or_else(|| "none".to_owned(), |nanos| nanos.to_string());
    Some(format!(
        "{MARKER_HEADER}\npath={path}\nsize={}\nmodified={modified}\n",
        exe.size
    ))
}

/// Parses [`marker_text`]. Every line it needs must be there once: a
/// truncated file, a partial write, or anything else gives `None`, which
/// the caller treats as no marker rather than as a crash.
fn parse_marker(text: &str) -> Option<Executable> {
    let mut lines = text.lines();
    if lines.next()? != MARKER_HEADER {
        return None;
    }
    let (mut path, mut size, mut modified) = (None, None, None);
    for line in lines.filter(|line| !line.is_empty()) {
        let (key, value) = line.split_once('=')?;
        match key {
            "path" if path.is_none() => path = Some(PathBuf::from(value)),
            "size" if size.is_none() => size = Some(value.parse::<u64>().ok()?),
            "modified" if modified.is_none() => {
                modified = Some(if value == "none" {
                    None
                } else {
                    Some(value.parse::<u128>().ok()?)
                });
            }
            _ => return None,
        }
    }
    Some(Executable {
        path: path?,
        size: size?,
        modified: modified?,
    })
}

/// The marker's path in the cache.
pub fn marker_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(MARKER_FILE)
}

/// A crash marker for one executable in a cache. Written before the title
/// starts and removed when `run` returns; a process that is killed leaves
/// it, and the next start of the same executable asks for one Safe Mode
/// run.
#[derive(Clone)]
pub struct CrashMarker {
    path: PathBuf,
    exe: Executable,
}

impl CrashMarker {
    /// The marker for `exe` under `cache_dir`; `None` when the executable
    /// cannot be identified (the run then starts without one).
    pub fn new(cache_dir: &Path, exe: &Path) -> Option<Self> {
        Executable::of(exe).ok().map(|exe| Self {
            path: marker_path(cache_dir),
            exe,
        })
    }

    /// Takes the marker a previous run may have left. `true` only when it
    /// names this exact executable: a forced termination, so Safe Mode is
    /// asked for once. A marker from an older build, or one that is
    /// truncated or corrupt, is removed and gives `false`; the marker is
    /// removed in every case it is read.
    pub fn take_previous(&self) -> bool {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return false;
        };
        let current = parse_marker(&text).is_some_and(|previous| previous == self.exe);
        self.clear();
        current
    }

    /// Writes the marker for this run, atomically: a temporary file in the
    /// same folder, synced, then renamed over the marker. A partial write
    /// is therefore never at the marker's path; a stale temporary file is
    /// never read.
    fn arm(&self) {
        let Some(text) = marker_text(&self.exe) else {
            tracing::warn!(
                "safe mode: crash marker not written: the executable path cannot be stored"
            );
            return;
        };
        if let Err(error) = write_atomic(&self.path, &text) {
            tracing::warn!(
                "safe mode: crash marker {} not written ({error})",
                self.path.display()
            );
        }
    }

    /// Arms the marker and registers its removal on orderly title shutdown
    /// (which exits through `TerminateProcess`, bypassing cleanup after `run`).
    pub fn arm_for_run(&self) {
        self.arm();
        #[cfg(windows)]
        {
            let marker = self.clone();
            victory_hle::modules::lifecycle::on_orderly_shutdown(Box::new(move || marker.clear()));
        }
    }

    /// Removes the marker: after a clean return from `run`, and again when
    /// an orderly shutdown begins, before `TerminateProcess` skips the
    /// cleanup after `run` returns. Removing a marker that is already gone
    /// is not an error.
    pub fn clear(&self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                "safe mode: crash marker {} not removed ({error})",
                self.path.display()
            ),
        }
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    // The cache's own writes are checked the same way `cache_subdir` checks
    // them: a marker never creates a folder inside the source tree.
    victory_core::ensure_outside_repo(dir).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{MARKER_FILE}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// The overrides a Safe Mode start makes. `strict` implies `safe`.
///
/// The console profile comes from `given` where the command line set it;
/// where it did not, Safe Mode takes the conservative Series S profile.
pub fn plan(safe: bool, strict: bool, cache_dir: &Path, given: Given) -> Plan {
    let safe = safe || strict;
    if !safe {
        return Plan {
            safe: false,
            strict: false,
            console: given.console,
            overrides: Vec::new(),
            left_alone: Vec::new(),
            given,
            from_previous_crash: false,
        };
    }

    let mut overrides = vec![
        Override {
            var: "VICTORY_NO_MODS",
            value: "1".to_owned(),
            why: "no mods are loaded; a mod can crash the title",
        },
        Override {
            var: "VICTORY_FRAMEGEN",
            value: "0".to_owned(),
            why: "DLSS frame generation off; its path touches the upscaler and reflex hooks",
        },
        Override {
            var: "VICTORY_FSR_FRAMEGEN",
            value: "0".to_owned(),
            why: "AMD FSR frame generation off; its path wraps the swap chain",
        },
        Override {
            var: "VICTORY_DISPLAY",
            value: "windowed".to_owned(),
            why: "windowed, so a swap-chain or fullscreen mode is not the cause",
        },
        Override {
            var: "VICTORY_PIPELINE_CACHE_DIR",
            value: pipelines_dir(cache_dir).to_string_lossy().into_owned(),
            why: "a separate pipeline cache; stale or corrupt normal caches are not read",
        },
        Override {
            var: "VICTORY_LIBRARY_DIR",
            value: String::new(),
            why: "no shared pipeline library overrides the safe cache",
        },
    ];
    if strict {
        overrides.extend([
            Override {
                var: "VICTORY_DLSS",
                value: "0".to_owned(),
                why: "DLSS upscaling off; the title runs its own upscaler path",
            },
            Override {
                var: "VICTORY_DLSS_RR",
                value: "0".to_owned(),
                why: "DLSS Ray Reconstruction off",
            },
            Override {
                var: "VICTORY_FSR_UPSCALE",
                value: "off".to_owned(),
                why: "AMD FSR upscaling off",
            },
            Override {
                var: "VICTORY_FSR_PATH",
                value: "0".to_owned(),
                why: "the title's FidelityFX upscaler path is left off",
            },
        ]);
    }

    // Chosen in `main` before the arguments are parsed, so `--safe-strict`
    // cannot set it; leave it out rather than move `agility::init`.
    let mut left_alone = Vec::new();
    if strict {
        left_alone.push((
            "VICTORY_AGILITY",
            "the Agility SDK runtime is chosen before the command line is read",
        ));
    }

    Plan {
        safe: true,
        strict,
        console: given.console.or(Some(Console::SeriesS)),
        overrides,
        left_alone,
        given,
        from_previous_crash: false,
    }
}

/// Puts the plan's variables in place and prints its banner to stdout and
/// the log. Call at the start of `run`, before mods, the advisor, or the
/// title reads the environment.
pub fn apply(plan: &Plan) {
    if !plan.safe {
        return;
    }
    for o in &plan.overrides {
        // SAFETY: at the start of `run`, before any worker or title thread
        // reads the environment.
        unsafe { std::env::set_var(o.var, &o.value) };
    }
    for line in banner(plan).lines() {
        println!("{line}");
        tracing::info!("{line}");
    }
}

/// The banner: every override and why, the console profile in effect,
/// and anything Safe Mode could not turn off. Empty when not in Safe Mode.
pub fn banner(plan: &Plan) -> String {
    if !plan.safe {
        return String::new();
    }
    let mut text = String::new();
    text.push_str(if plan.strict {
        "SAFE MODE (strict): crash-recovery overrides for this run only\n"
    } else {
        "SAFE MODE: crash-recovery overrides for this run only\n"
    });
    if plan.from_previous_crash {
        text.push_str(
            "  reason                            the previous run of this executable ended without a clean exit (crash marker)\n",
        );
    }
    for o in &plan.overrides {
        let shown = if o.value.is_empty() {
            format!("{}=", o.var)
        } else {
            format!("{}={}", o.var, o.value)
        };
        text.push_str(&format!("  {shown:<34}  {}\n", o.why));
    }
    let from = |given: bool| {
        if given {
            "the command line's"
        } else {
            "the command line gave none"
        }
    };
    if let Some(console) = plan.console {
        text.push_str(&format!(
            "  {:<34}  {} ({})\n",
            "console",
            console_name(console),
            from(plan.given.console.is_some())
        ));
    }
    for (var, why) in &plan.left_alone {
        text.push_str(&format!("  {:<34}  not changed: {why}\n", var));
    }
    text
}

fn console_name(console: Console) -> &'static str {
    match console {
        Console::SeriesX => "Series X",
        Console::SeriesS => "Series S",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> PathBuf {
        std::env::temp_dir().join("victory-safe-mode-cache")
    }

    fn value<'a>(plan: &'a Plan, var: &str) -> Option<&'a str> {
        plan.overrides
            .iter()
            .find(|o| o.var == var)
            .map(|o| o.value.as_str())
    }

    fn safe_plan() -> Plan {
        plan(true, false, &cache(), Given::default())
    }

    #[test]
    fn without_safe_mode_nothing_is_overridden() {
        let given = Given {
            console: Some(Console::SeriesX),
        };
        let plan = plan(false, false, &cache(), given);
        assert!(!plan.safe);
        assert!(plan.overrides.is_empty());
        assert!(plan.left_alone.is_empty());
        assert_eq!(plan.console, Some(Console::SeriesX));
        assert_eq!(banner(&plan), "");
    }

    #[test]
    fn safe_turns_off_the_optional_pieces() {
        let plan = safe_plan();
        assert_eq!(value(&plan, "VICTORY_NO_MODS"), Some("1"));
        assert_eq!(value(&plan, "VICTORY_FRAMEGEN"), Some("0"));
        assert_eq!(value(&plan, "VICTORY_FSR_FRAMEGEN"), Some("0"));
        assert_eq!(value(&plan, "VICTORY_DISPLAY"), Some("windowed"));
        assert_eq!(
            value(&plan, "VICTORY_PIPELINE_CACHE_DIR"),
            Some(cache().join("safe-pipelines").to_string_lossy().as_ref())
        );
        assert_eq!(value(&plan, "VICTORY_LIBRARY_DIR"), Some(""));
        // Policy invariant: never touch third-party DLL hijacking env vars.
        assert!(plan.overrides.iter().all(|o| !o.var.contains("MFG_UNLOCKER")));
        // Upscaler disables are strict's.
        assert_eq!(value(&plan, "VICTORY_DLSS"), None);
        assert_eq!(value(&plan, "VICTORY_DLSS_RR"), None);
        assert_eq!(value(&plan, "VICTORY_FSR_UPSCALE"), None);
        assert!(plan.left_alone.is_empty());
    }

    #[test]
    fn strict_adds_upscaler_disables_without_breaking_dlss_mode_parser() {
        let plan = plan(true, true, &cache(), Given::default());
        assert!(plan.strict);
        assert_eq!(value(&plan, "VICTORY_DLSS"), Some("0"));
        assert_eq!(value(&plan, "VICTORY_DLSS_RR"), Some("0"));
        assert_eq!(value(&plan, "VICTORY_FSR_UPSCALE"), Some("off"));
        assert_eq!(value(&plan, "VICTORY_FSR_PATH"), Some("0"));
        // VICTORY_DLSS_MODE must NOT be set to "off" (streamline::Asked rejects it).
        assert_eq!(value(&plan, "VICTORY_DLSS_MODE"), None);
        // The one thing strict cannot apply early enough is said.
        assert_eq!(plan.left_alone.len(), 1);
        assert_eq!(plan.left_alone[0].0, "VICTORY_AGILITY");
    }

    #[test]
    fn strict_alone_is_safe_too() {
        let plan = plan(false, true, &cache(), Given::default());
        assert!(plan.safe && plan.strict);
        assert_eq!(value(&plan, "VICTORY_NO_MODS"), Some("1"));
        assert_eq!(value(&plan, "VICTORY_DLSS"), Some("0"));
        assert_eq!(value(&plan, "VICTORY_FSR_UPSCALE"), Some("off"));
    }

    #[test]
    fn safe_defaults_the_console_to_series_s_and_keeps_explicit_cli_console() {
        let plan_default = safe_plan();
        assert_eq!(plan_default.console, Some(Console::SeriesS));

        let given = Given {
            console: Some(Console::SeriesX),
        };
        let plan_explicit = plan(true, false, &cache(), given);
        assert_eq!(plan_explicit.console, Some(Console::SeriesX));
        assert_eq!(value(&plan_explicit, "VICTORY_NO_MODS"), Some("1"));
        assert_eq!(value(&plan_explicit, "VICTORY_FRAMEGEN"), Some("0"));
    }

    #[test]
    fn the_safe_pipeline_cache_is_beside_the_normal_one_and_outside_the_tree() {
        let safe = pipelines_dir(&cache());
        assert_eq!(safe, cache().join("safe-pipelines"));
        assert_ne!(safe, cache().join("pipelines"));
        assert!(!safe.starts_with(env!("CARGO_MANIFEST_DIR")));
        assert!(victory_core::ensure_outside_repo(&safe).is_ok());
    }

    #[test]
    fn the_banner_lists_every_override_and_console() {
        let text = banner(&safe_plan());
        for important in [
            "SAFE MODE",
            "VICTORY_NO_MODS=1",
            "VICTORY_FRAMEGEN=0",
            "VICTORY_FSR_FRAMEGEN=0",
            "VICTORY_DISPLAY=windowed",
            "safe-pipelines",
            "Series S",
        ] {
            assert!(text.contains(important), "{important} not in:\n{text}");
        }
        assert!(!text.contains("VICTORY_DLSS=0"), "{text}");
        assert!(!text.contains("MFG_UNLOCKER"), "{text}");
    }

    #[test]
    fn the_strict_banner_names_what_it_adds_and_what_it_leaves_alone() {
        let text = banner(&plan(true, true, &cache(), Given::default()));
        assert!(text.contains("SAFE MODE (strict)"), "{text}");
        assert!(text.contains("VICTORY_DLSS=0"), "{text}");
        assert!(text.contains("VICTORY_DLSS_RR=0"), "{text}");
        assert!(text.contains("VICTORY_FSR_UPSCALE=off"), "{text}");
        assert!(text.contains("VICTORY_AGILITY"), "{text}");
        assert!(text.contains("not changed"), "{text}");
    }

    #[test]
    fn the_banner_says_when_the_command_line_gave_a_console() {
        let given = Given {
            console: Some(Console::SeriesX),
        };
        let text = banner(&plan(true, false, &cache(), given));
        assert!(text.contains("Series X (the command line's)"), "{text}");
    }

    #[test]
    fn safe_mode_and_strict_mode_come_from_the_environment() {
        for on in ["1", "true", "on", "yes", " TRUE "] {
            assert_eq!(env_flags(Some(on), None), (true, false), "{on:?}");
            assert_eq!(env_flags(None, Some(on)), (true, true), "{on:?}");
        }
        for off in ["", "0", "false", "no", "off"] {
            assert_eq!(env_flags(Some(off), Some(off)), (false, false), "{off:?}");
        }
        assert_eq!(env_flags(None, None), (false, false));
    }

    /// A folder of this test's own, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "victory-safe-mode-marker-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("the test folder");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_exe(dir: &Path, bytes: &[u8]) -> PathBuf {
        let exe = dir.join("game_scarlett_master.exe");
        std::fs::write(&exe, bytes).expect("the test executable");
        exe
    }

    #[test]
    fn a_clean_exit_clears_the_crash_marker() {
        let dir = Scratch::new("clean");
        let exe = write_exe(dir.path(), b"build 1");
        let cache = dir.path().join("cache");
        let marker = CrashMarker::new(&cache, &exe).expect("a marker");
        marker.arm();
        assert!(marker.path.exists(), "armed before the title starts");
        marker.clear();
        assert!(!marker.path.exists(), "removed on a clean return");
        assert!(
            !marker.take_previous(),
            "nothing is left to ask for safe mode"
        );
    }

    #[test]
    fn a_forced_termination_asks_for_exactly_one_safe_start() {
        let dir = Scratch::new("killed");
        let exe = write_exe(dir.path(), b"build 1");
        let running = CrashMarker::new(dir.path(), &exe).expect("a marker");
        running.arm();
        drop(running);

        let next = CrashMarker::new(dir.path(), &exe).expect("a marker");
        assert!(next.take_previous(), "the next start is Safe Mode");
        assert!(!next.path.exists(), "the marker is consumed");
        assert!(!next.take_previous(), "only one start is forced");
    }

    #[cfg(windows)]
    #[test]
    fn an_orderly_close_clears_the_marker_before_the_next_launch() {
        let dir = Scratch::new("orderly-close");
        let exe = write_exe(dir.path(), b"build 1");
        let cache = dir.path().join("cache");
        let marker = CrashMarker::new(&cache, &exe).expect("a marker");
        marker.arm_for_run();
        assert!(marker.path.exists(), "armed before the title starts");

        victory_hle::modules::lifecycle::run_orderly_shutdown_hooks();
        assert!(
            !marker.path.exists(),
            "removed when the orderly shutdown begins"
        );

        let relaunched = CrashMarker::new(&cache, &exe).expect("a marker");
        assert!(
            !relaunched.take_previous(),
            "a normal close does not ask for Safe Mode"
        );
    }

    #[test]
    fn an_updated_executable_invalidates_an_old_marker() {
        let dir = Scratch::new("updated");
        let exe = write_exe(dir.path(), b"old build");
        let old = CrashMarker::new(dir.path(), &exe).expect("a marker");
        old.arm();

        std::fs::write(&exe, b"new build with a different size").expect("the updated executable");
        let updated = CrashMarker::new(dir.path(), &exe).expect("a marker");
        assert!(!updated.take_previous(), "an older build's marker is stale");
        assert!(!updated.path.exists(), "the stale marker is cleared");

        let other = dir.path().join("other.exe");
        std::fs::write(&other, b"same bytes").expect("the other executable");
        let other_marker = CrashMarker::new(dir.path(), &other).expect("a marker");
        other_marker.arm();
        let current = CrashMarker::new(dir.path(), &exe).expect("a marker");
        assert!(
            !current.take_previous(),
            "another executable's marker is stale"
        );
        assert!(!current.path.exists(), "the stale marker is cleared");
    }

    #[test]
    fn partial_and_corrupt_markers_are_ignored_and_cleared() {
        let dir = Scratch::new("partial");
        let exe = write_exe(dir.path(), b"build 1");
        let marker = CrashMarker::new(dir.path(), &exe).expect("a marker");
        for text in [
            "",
            "victory-safe-mode-marker=1\n",
            "victory-safe-mode-marker=1\npath=C:\\game.exe\nsize=12\n",
            "victory-safe-mode-marker=2\npath=C:\\game.exe\nsize=12\nmodified=3\n",
            "victory-safe-mode-marker=1\npath=C:\\game.exe\nsize=not-a-number\nmodified=3\n",
            "victory-safe-mode-marker=1\npath=C:\\game.exe\nsize=12\nmodified=3\nextra=4\n",
            "not a marker at all\n",
        ] {
            std::fs::write(&marker.path, text).expect("the test marker");
            assert!(!marker.take_previous(), "treated as absent: {text:?}");
            assert!(!marker.path.exists(), "cleared: {text:?}");
        }
    }

    #[test]
    fn marker_writes_are_atomic_and_replace_an_older_marker() {
        let dir = Scratch::new("atomic");
        let exe = write_exe(dir.path(), b"build 1");
        let marker = CrashMarker::new(dir.path(), &exe).expect("a marker");
        marker.arm();
        let first = std::fs::read_to_string(&marker.path).expect("the marker");
        assert_eq!(parse_marker(&first), Some(marker.exe.clone()), "{first}");
        marker.arm();
        let second = std::fs::read_to_string(&marker.path).expect("the marker");
        assert_eq!(parse_marker(&second), Some(marker.exe.clone()), "{second}");
        let temporary: Vec<_> = std::fs::read_dir(dir.path())
            .expect("the test folder")
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.contains(MARKER_FILE) && name.ends_with(".tmp")
            })
            .collect();
        assert!(temporary.is_empty(), "a temporary write was left behind");

        let partial = dir
            .path()
            .join(format!(".{MARKER_FILE}.{}.tmp", std::process::id()));
        std::fs::write(&partial, "victory-safe-mode-marker=1\npath=half")
            .expect("the partial file");
        marker.clear();
        assert!(
            !marker.take_previous(),
            "a partial temporary file is never read as the marker"
        );
    }

    #[test]
    fn a_marker_is_never_written_inside_the_source_tree() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("safe-mode-marker-never-made");
        let marker = CrashMarker {
            path: marker_path(&dir),
            exe: Executable {
                path: PathBuf::from("game.exe"),
                size: 1,
                modified: None,
            },
        };
        marker.arm();
        assert!(!dir.exists(), "the marker policy refused the source tree");
    }

    #[test]
    fn a_previous_crash_is_named_in_the_banner() {
        let plan = safe_plan().from_previous_crash();
        assert!(plan.from_previous_crash);
        let text = banner(&plan);
        assert!(text.contains("previous run"), "{text}");
        assert!(text.contains("crash marker"), "{text}");
    }
}
