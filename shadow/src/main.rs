// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

#![expect(clippy::exit, reason = "the exit code tells scripts what happened")]

use clap::Parser;
use shadow::cli::app::{App, Commands};
use shadow::mcp::Role;

fn main() {
    // Building the clap parser needs more than Windows' 1 MiB main stack in debug builds.
    let main = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(real_main);
    if !matches!(main.map(|t| t.join()), Ok(Ok(()))) {
        std::process::exit(101);
    }
}

fn real_main() {
    // Older Windows consoles print colour codes as text unless asked not to.
    #[cfg(windows)]
    let _ = colored::control::set_virtual_terminal(true);
    if let Err(e) = run() {
        eprintln!("shadow: error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    // clap's own exit code for errors is 2; shadow uses 1 for every failure.
    let app = App::try_parse().unwrap_or_else(|e| {
        let code = if e.use_stderr() { 1 } else { 0 };
        if e.use_stderr() && std::env::args().any(|a| a == "--json") {
            let line = e.to_string();
            let line = line
                .lines()
                .next()
                .unwrap_or_default()
                .trim_start_matches("error: ");
            println!("{}", serde_json::json!({"error": line, "code": code}));
        } else {
            let _ = e.print();
        }
        std::process::exit(code);
    });
    // The server never opens the project: each tool call runs the CLI itself.
    if let Commands::Mcp(args) = app.command {
        let role = if args.worker {
            Role::Worker
        } else if args.reviewer {
            Role::Reviewer
        } else if app.chief {
            Role::Chief
        } else if args.lead {
            Role::Lead
        } else {
            anyhow::bail!("choose --lead, --worker or --reviewer, with --agent <name>");
        };
        return shadow::mcp::serve(role, app.agent, args.tags);
    }
    let json = app.command.json();
    let result = shadow::cli::commands::handle_command(app.command, app.agent, app.chief);
    if let (true, Err(e)) = (json, &result) {
        println!(
            "{}",
            serde_json::json!({"error": format!("{e:#}"), "code": 1})
        );
    }
    result
}
