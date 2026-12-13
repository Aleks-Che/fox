//! Native Windows GUI launcher for VIctory.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod config;
mod crash_diag;
mod live;
mod pc_check;
mod runner;
mod save_import;
mod stats;
#[cfg(windows)]
mod ui;

fn main() {
    #[cfg(windows)]
    ui::run();
}
