// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "One project, a workspace for everyone",
    after_help = "Typical use:\n  shadow new fix-login\n  shadow exec fix-login -- npm test\n  shadow diff fix-login\n  shadow merge fix-login\n\nExit status: 0 on success, 1 on errors and merge conflicts, or that of the command run by `exec`."
)]
pub struct App {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Set up shadow in the current folder.
    Init {
        /// Also explain shadow to coding agents in the project's AGENTS.md.
        #[arg(long)]
        agents: bool,
    },
    /// Create a workspace: a separate copy of the project to work in.
    New {
        name: String,
        /// Start from another workspace instead of the project.
        #[arg(long)]
        parent: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Open a shell in a workspace. Scripts get its path printed instead.
    Checkout { name: String },
    /// Print the workspace directory path (keep-alive: refreshes its heartbeat).
    ///
    /// Intended for scripts and agents: `cd "$(shadow path <name>)"`.
    Path { name: String },
    /// Refresh a workspace's heartbeat without entering it.
    Touch { name: String },
    /// List the workspaces and how many files each has changed.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Show what a workspace changed since it was created.
    Diff {
        name: String,
        /// Print only the changed paths, as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a command in a workspace: `shadow exec <name> -- <command>`.
    Exec {
        name: String,
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Save the current files of the workspace you are in as a checkpoint.
    Commit {
        #[arg(short, long)]
        message: String,
    },
    /// List checkpoints.
    Log {
        #[arg(long)]
        json: bool,
    },
    /// Put a workspace's files back to a checkpoint (id from `shadow log`).
    ///
    /// The current files are saved as a checkpoint first.
    Restore { checkpoint: String },
    /// Merge a workspace into the project, or two into a new workspace.
    ///
    /// On conflicts nothing is merged. Edit the staged files it names until no
    /// conflict markers are left, then run the same command again.
    Merge {
        /// One workspace promotes into the root; two workspaces integrate into
        /// a new workspace (requires `--out`).
        workspaces: Vec<String>,
        #[arg(long)]
        out: Option<String>,
        /// Show what the merge would do; change nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove a workspace without merging it. `undo` brings it back.
    Drop { name: String },
    /// Roll back the latest new, commit, restore, merge or drop.
    Undo,
}
