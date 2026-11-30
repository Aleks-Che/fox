//! Native Windows GUI launcher for VIctory.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod config;
mod runner;
#[cfg(windows)]
mod ui;

fn main() {
    #[cfg(windows)]
    ui::run();
}
