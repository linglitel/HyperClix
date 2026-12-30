//! Single-process pure-Rust GPUI desktop entry point for HyperClix.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;

fn main() -> Result<()> {
    let background = std::env::args().any(|arg| arg == "--background");
    hyperclix_app::ui::run(background)
}
