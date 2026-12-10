//! Native Windows GUI launcher for VIctory.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod config;
#[allow(dead_code)] // the Graphics tab's live slider (GUI pass) writes through it
mod live;
mod runner;
#[cfg(windows)]
mod ui;

fn main() {
    #[cfg(windows)]
    ui::run();
}
