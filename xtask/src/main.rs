//! Repository maintenance. Run with `cargo xtask <command>`.

mod agility;
mod policy;

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Enforce the asset policy: the repository holds only small text files
    /// we wrote. Checks tracked and untracked-but-not-ignored files.
    Policy {
        /// Check only what is staged for commit (used by the pre-commit hook).
        #[arg(long)]
        staged: bool,
    },
    /// Point git at .githooks/ so every commit runs the policy check.
    InstallHooks,
    /// Download and stage the DirectX 12 Agility SDK (`D3D12Core.dll` and
    /// `d3d12SDKLayers.dll`) next to `victory.exe` (required on Windows 10).
    Agility {
        /// Cargo target profile directory under `target/` (`release`, `diag`,
        /// `debug`). May be passed multiple times. Defaults to all three when
        /// `--dir` is not given.
        #[arg(long)]
        profile: Vec<String>,
        /// Additional directory to stage `D3D12\` into (next to `victory.exe`).
        /// May be passed multiple times.
        #[arg(long)]
        dir: Vec<PathBuf>,
        /// Use an already-downloaded `Microsoft.Direct3D.D3D12` `.nupkg`
        /// instead of downloading from NuGet (still SHA-256 verified).
        #[arg(long)]
        nupkg: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let root = workspace_root();
    match Cli::parse().command {
        Cmd::Policy { staged } => policy::run(&root, staged),
        Cmd::InstallHooks => {
            let status = Command::new("git")
                .args(["config", "core.hooksPath", ".githooks"])
                .current_dir(&root)
                .status()
                .context("running git")?;
            anyhow::ensure!(
                status.success(),
                "git config failed (is this a git repository?)"
            );
            println!("hooks installed: commits now run `cargo xtask policy --staged`");
            Ok(())
        }
        Cmd::Agility {
            profile,
            dir,
            nupkg,
        } => agility::run(&root, profile, dir, nupkg),
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .into()
}
