// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The commands, by topic. This file finds the project and picks the command.

use crate::cli::app::*;
use crate::cli::queue::*;
use crate::co_w::cargo::reuse_dependencies;
use crate::engine::heartbeat::Heartbeat;
use crate::engine::snapshot::{Blob, ChangeKind, workspace_changes, workspace_changes_quick};
use crate::engine::workspace::{
    BASELINE_DIR, Engine, MAX_TAGS, Seat, agent_name, check_unfrozen, review_copy_name, same,
    validate_tag,
};
use crate::merger::conflicts::{self, CleanSync, FileConflict, MergeReport};
use crate::merger::diff3::{as_text, compare};
use crate::storage::db::Db;
use crate::storage::models::{Details, Event, TaskState, Workspace, WorkspaceStatus};
use crate::utils::fs::canonicalize;
use crate::utils::process::{
    Limits, alive, checkout_command, find_program, ignore_ctrl_c, run_command, shell_path,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use colored::*;
use rayon::prelude::*;
use serde_json::json;
use similar::DiffTag;
use std::env;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

// A reader may close stdout early (`shadow diff x | head -1`); std's println! would panic.
macro_rules! println {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        match writeln!(std::io::stdout(), $($arg)*) {
            Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => panic!("writing output: {e}"),
            _ => {}
        }
    }};
}

mod init;
mod merge;
mod status;
mod task;
mod watch;
mod work;

use init::*;
use merge::*;
use status::*;
use task::*;
use watch::*;
use work::*;

/// What a command answers: `json` for programs, `text` for people. The default prints nothing.
#[derive(Default)]
pub(super) struct Reply {
    json: String,
    text: String,
    /// Why it failed. A program sees that in the answer and in the exit code.
    error: Option<String>,
}

impl Reply {
    pub(super) fn new(json: serde_json::Value, text: impl Into<String>) -> Self {
        Self {
            json: json.to_string(),
            text: text.into(),
            error: None,
        }
    }

    /// For a step that went well.
    pub(super) fn done(json: serde_json::Value, text: String) -> Self {
        Self::new(json, format!("{} {text}", "✓".green()))
    }

    /// For a list or a report: indented JSON, and a line of text for each entry.
    fn list(json: &impl serde::Serialize, lines: Vec<String>) -> Result<Self> {
        Ok(Self {
            json: serde_json::to_string_pretty(json)?,
            text: lines.join("\n"),
            error: None,
        })
    }

    pub(super) fn failed(self, error: String) -> Self {
        Self {
            error: Some(error),
            ..self
        }
    }

    fn print(self, json: bool) -> Result<()> {
        let out = if json { self.json } else { self.text };
        if !out.is_empty() {
            println!("{out}");
        }
        match self.error {
            None => Ok(()),
            // The answer says what went wrong; an error object after it would not be one value.
            Some(_) if json => std::process::exit(1),
            Some(error) => Err(anyhow::anyhow!(error)),
        }
    }
}

pub fn handle_command(cmd: Commands, agent: Option<String>, chief: bool) -> Result<()> {
    let json = cmd.json();
    let agent = acting_agent(agent)?;
    let chief = chief || env::var("SHADOW_CHIEF").is_ok_and(|v| v == "1");
    let cwd = env::current_dir()?;
    let engine = open_project(&cmd, &cwd)?.acting_as(agent.as_deref(), chief);
    // Windows does not move a directory that is some program's current one, and
    // a merge or drop may be run from inside the workspace.
    env::set_current_dir(engine.root())?;
    if let Some(name) = engine.recovered() {
        eprintln!(
            "{} an interrupted merge of '{name}' was rolled back; the project and the workspace \
             are as they were before it",
            "!".yellow()
        );
        if matches!(cmd, Commands::Undo(_)) {
            return Reply::new(json!({"recovered": name}), "").print(json);
        }
    }
    let here = |name: &Option<String>| match name {
        Some(name) => engine.find(name),
        None => engine.find_by_path(&cwd),
    };

    let reply = match cmd {
        Commands::Init(args) => cmd_init(&engine, &args),
        Commands::New(args) => cmd_new(&engine, args),
        Commands::Promote(args) => cmd_promote(&engine, &here(&args.name)?, &args),
        Commands::Approve(args) => cmd_approve(&engine, &args),
        Commands::Demote(args) => cmd_demote(&engine, &args),
        Commands::Fail(args) => cmd_fail(&engine, &here(&args.name)?, &args),
        Commands::Claim(args) => cmd_claim(&engine, &args),
        Commands::Release(args) => cmd_release(&engine, &args),
        Commands::Reassign(args) => cmd_reassign(&engine, &args),
        Commands::Task(args) => cmd_task(&engine, &args),
        Commands::Tag(args) => cmd_tag(&engine, &args),
        Commands::Events(args) => cmd_events(engine, &args),
        Commands::Wait(args) => cmd_wait(engine, &args),
        Commands::Status(args) => cmd_status(engine, &args),
        Commands::Checkout(args) => cmd_checkout(engine, &args),
        Commands::Path(args) => cmd_path(&engine, &args),
        Commands::Touch(args) => engine.touch(&args.name).map(|()| Reply::default()),
        Commands::Diff(args) => cmd_diff(engine, &args),
        Commands::Exec(args) => cmd_exec(engine, &args),
        Commands::Commit(args) => cmd_commit(&engine, &here(&args.name)?, &args),
        Commands::Log(args) => cmd_log(&engine, &args),
        Commands::Restore(args) => cmd_restore(&engine, &args),
        Commands::Drop(args) => cmd_drop(&engine, &args),
        Commands::Undo(_) => cmd_undo(&engine),
        Commands::Merge(args) => cmd_merge(&engine, &args),
        Commands::Conflicts(args) => cmd_conflicts(&engine, &args),
        Commands::Resolve(args) => cmd_resolve(&engine, &args),
        Commands::Sync(args) => cmd_sync(&engine, &args),
        Commands::Revert(args) => cmd_revert(&engine, &args),
        Commands::Mcp(_) => anyhow::bail!("shadow mcp is served before the project is opened"),
    }?;
    reply.print(json)
}

/// The agent given by `--agent` or `SHADOW_AGENT`. None is fine, an empty name is a mistake.
fn acting_agent(flag: Option<String>) -> Result<Option<String>> {
    let Some(name) = flag.or_else(|| env::var("SHADOW_AGENT").ok()) else {
        return Ok(None);
    };
    anyhow::ensure!(!name.is_empty(), "the agent name is empty");
    agent_name(&name).map(Some)
}

fn open_project(cmd: &Commands, cwd: &Path) -> Result<Engine> {
    // Only these two set up a project: any other command run in the wrong folder must
    // not leave a `.shadow` there.
    if matches!(cmd, Commands::Init(_) | Commands::New(_)) {
        return Engine::open_discovered(cwd);
    }
    let root = Engine::discover(cwd).context(
        "not inside a shadow project (no .shadow metadata found in this or any \
         parent directory); run `shadow init` first",
    )?;
    Engine::open(&root)
}

/// Say why there is no answer, then exit with a `code` of its own.
fn give_up(why: &str, code: i32, json: bool) -> ! {
    match json {
        true => println!("{}", json!({"error": why, "code": code})),
        false => eprintln!("{why}"),
    }
    std::process::exit(code)
}

/// `--tag` values, checked and capped like a workspace's tags.
fn tag_list(tags: &[String]) -> Result<Vec<String>> {
    // Tags are stored lowercase, so `ui` and `UI` are the same tag.
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = validate_tag(tag)?;
        if !out.contains(&tag) {
            out.push(tag);
        }
    }
    anyhow::ensure!(
        out.len() <= MAX_TAGS,
        "a workspace can have at most {MAX_TAGS} tags"
    );
    Ok(out)
}

/// Whether a task was handed to review and not sent back: its files are frozen.
pub(super) fn promoted(ws: &Workspace) -> bool {
    matches!(ws.state, Some(TaskState::Review | TaskState::Approved))
}

pub(super) fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max - 3).collect();
    format!("{head}...")
}

#[cfg(test)]
mod tests;
