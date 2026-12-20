// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

use clap::Parser;
use shadow::cli::app::App;

fn main() {
    // Older Windows consoles print colour codes as text unless asked not to.
    #[cfg(windows)]
    let _ = colored::control::set_virtual_terminal(true);
    if let Err(e) = run() {
        eprintln!("shadow: error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let app = App::parse();
    shadow::cli::commands::handle_command(app.command)
}
