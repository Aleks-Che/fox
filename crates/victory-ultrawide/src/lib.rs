//! Ultrawide and any-resolution support, built into VIctory.
//!
//! Ported from VI-Ultrawide v0.1.9 by outcome (<https://github.com/outcome/VI-Ultrawide>,
//! commit 2368fc4) and VODKA (`crates/larp-ultrawide`, GPL-3.0-or-later).
//!
//! Supports both synchronous in-memory application ([`apply_in_memory`], preferred
//! from `apps/victory/src/run.rs` right after mapping the title image and before
//! starting title threads) and background `uw-options.ini` startup ([`start`] /
//! [`start_at`] / [`settle`]).
#![allow(unsafe_code)]

mod options;
mod patches;
mod sys;
mod tiles;
mod window;

use std::path::PathBuf;

pub use options::{Borderless, DisableUpscaling, Options};
pub use patches::{apply_in_memory, host_covers};
use sys::{SetEnvironmentVariableW, wide};

fn set_env(k: &str, v: &str) {
    unsafe { SetEnvironmentVariableW(wide(k).as_ptr(), wide(v).as_ptr()) };
}

/// What [`start`] / [`start_at`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    /// The resolution the title is patched for, when one is set (`res_x`/`res_y` or `auto_res`).
    pub res: Option<(u32, u32)>,
    /// True when any memory patch was asked for (and the patcher thread started).
    pub patching: bool,
    /// The options file.
    pub ini: PathBuf,
}

/// Loads (or creates / tops up) `uw-options.ini` inside `dir` and returns the parsed [`Options`].
pub fn load_options(dir: PathBuf) -> Options {
    let _ = std::fs::create_dir_all(&dir);
    let _ = sys::DIR.set(dir);
    options::options()
}

/// Spawns the borderless fullscreen watcher thread when `mode != Borderless::Off`.
pub fn start_borderless_watcher(mode: Borderless, res: Option<(u32, u32)>) {
    if mode != Borderless::Off {
        std::thread::Builder::new()
            .name("ultrawide-window".into())
            .spawn(move || window::borderless_watcher(mode, res))
            .ok();
    }
}

/// Reads `uw-options.ini` in `dir` (created there on first start) and starts
/// the patcher and the borderless watcher it asks for. `game_dir` is the
/// title's folder, for the version check (its `MicrosoftGame.Config`).
/// Call once, before the title is mapped.
pub fn start(dir: PathBuf, game_dir: Option<PathBuf>) -> Started {
    start_at(dir, game_dir, None)
}

/// [`start`], or with `hosted`: only the resolution, aspect and UI patches at
/// that size, for a host Resolution option asking for a size the title does not
/// list (e.g. 16:10 or 21:9). `uw-options.ini` is then neither read nor made,
/// and the back-buffer block, the render-target heaps and the page pool are left
/// to the host ([`Options::hosted`]).
pub fn start_at(dir: PathBuf, game_dir: Option<PathBuf>, hosted: Option<(u32, u32)>) -> Started {
    let _ = std::fs::create_dir_all(&dir);
    let _ = sys::DIR.set(dir.clone());
    if let Some(game) = game_dir
        && std::env::var_os("VICTORY_GAME_DIR").is_none()
    {
        set_env("VICTORY_GAME_DIR", &game.to_string_lossy());
    }
    patches::restore_exe();
    let o = match hosted {
        Some(res) => Options {
            res: Some(res),
            hosted: true,
            ..Default::default()
        },
        None => options::options(),
    };
    if o.disable_upscaling != DisableUpscaling::Off {
        set_env("VICTORY_RENDER_SCALE", "1");
    }
    let patching = patches::wanted(&o);
    if patching {
        let o2 = o.clone();
        std::thread::Builder::new()
            .name("ultrawide-patcher".into())
            .spawn(move || patches::memory_patcher(o2))
            .ok();
    }
    start_borderless_watcher(o.borderless, o.res);
    Started {
        res: o.res,
        patching,
        ini: dir.join("uw-options.ini"),
    }
}

/// Whether the patches [`start_at`] asked for are in the game, for sizing memory
/// from them: `true` once every patch of its list is written (waiting while they
/// are being written); otherwise `false`, and the patcher then writes none for
/// the rest of the run.
pub fn settle() -> bool {
    patches::GATE.settle()
}

/// The size the UI is laid out at for a `res` output with the default
/// `hud_scale` (4K proportions: at least 3840x2160 in both directions, so
/// 3840x2400 at 16:10), which the Series S UI plane's target is sized to.
pub fn ui_size(res: (u32, u32)) -> (u32, u32) {
    let o = Options {
        res: Some(res),
        ..Default::default()
    };
    patches::ui_size(&o).unwrap_or(res)
}
