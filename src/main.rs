//! `clipsmith` — the tray application.
//!
//! This binary is a Windows-subsystem executable, so starting it from Explorer,
//! a shortcut or the Run key never opens a console window. The headless test
//! harness lives in the separate `clipsmith-cli` console binary.

#![cfg_attr(not(test), windows_subsystem = "windows")]

fn main() {
    clipsmith::app::run_gui();
}
