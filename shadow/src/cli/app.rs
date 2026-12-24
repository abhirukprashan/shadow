// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};

/// A duration such as `90`, `30s`, `5m` or `2h`; a bare number is seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let bad = || format!("'{text}' is not a duration like 30s, 5m or 2h");
    let (digits, unit) = match text.chars().last() {
        Some('s') => (&text[..text.len() - 1], 1),
        Some('m') => (&text[..text.len() - 1], 60),
        Some('h') => (&text[..text.len() - 1], 3600),
        _ => (text, 1),
    };
    let n: u64 = digits.parse().map_err(|_| bad())?;
    match n.checked_mul(unit) {
        Some(secs) if secs > 0 => Ok(Duration::from_secs(secs)),
        _ => Err(bad()),
    }
}

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "One project, a workspace for everyone",
    after_help = "Typical use:\n  shadow new fix-login\n  shadow exec fix-login -- npm test\n  shadow diff fix-login\n  shadow merge fix-login\n\nExit status: 0 on success, 1 on errors and merge conflicts, or that of the command run by `exec`."
)]
pub struct App {
    /// Who is acting: the owner, a reviewer or the leader (no name). Also `SHADOW_AGENT`. Case is ignored.
    #[arg(long, global = true, value_name = "NAME")]
    pub agent: Option<String>,
    /// Act as the chief: any lead action on any task. Also `SHADOW_CHIEF=1`.
    #[arg(long, global = true)]
    pub chief: bool,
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
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a workspace: a separate copy of the project to work in.
    New {
        /// The workspace name.
        name: String,
        /// Start from another workspace instead of the project.
        #[arg(long)]
        parent: Option<String>,
        /// Who the workspace is for.
        #[arg(long)]
        owner: Option<String>,
        /// What the workspace is for.
        #[arg(short, long)]
        description: Option<String>,
        /// Mark it as an agent's task: it starts as `working` until `shadow promote`.
        #[arg(long)]
        task: bool,
        /// What the task is for: the brief its agents work from.
        #[arg(long, requires = "task", conflicts_with = "brief_file")]
        brief: Option<String>,
        /// Read the brief from a file (up to 64 KiB).
        #[arg(long, requires = "task", value_name = "PATH")]
        brief_file: Option<PathBuf>,
        /// Approvals needed before the task can merge.
        #[arg(long, requires = "task", value_parser = clap::value_parser!(u32).range(1..), default_value = "1")]
        reviews: u32,
        /// Tag the workspace (repeatable): `claim --tag` and `status --tag` select by tags.
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Hand a working task to review, with a one-line summary. Only its owner may.
    ///
    /// Without a name, the workspace containing the current folder is used.
    Promote {
        /// The workspace; the current folder if omitted.
        name: Option<String>,
        /// A one-line message saying why.
        #[arg(short, long, visible_alias = "summary")]
        message: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a task in review as a reviewer who is not its owner.
    ///
    /// Once enough reviewers approve, the task is approved and can merge.
    Approve {
        /// The workspace name.
        name: String,
        /// A one-line message saying why.
        #[arg(short, long, visible_alias = "note")]
        message: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send a task in review back to working, with the reviewer's findings.
    Demote {
        /// The workspace name.
        name: String,
        /// A one-line message saying why.
        #[arg(short, long, visible_alias = "note")]
        message: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Mark a task as failed. Only its owner may. Without a name, uses the current folder.
    Fail {
        /// The workspace; the current folder if omitted.
        name: Option<String>,
        /// A one-line message saying why.
        #[arg(short, long)]
        message: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Claim the oldest task that needs an owner (`worker`) or a review (`reviewer`).
    ///
    /// Exit 3 when there is nothing to claim. A reviewer gets a copy to test in.
    Claim {
        /// Claim exactly this task instead of the oldest one.
        name: Option<String>,
        /// Claim as a `worker` (a task needing an owner) or a `reviewer` (a task in review).
        #[arg(long, value_parser = ["worker", "reviewer"], default_value = "worker")]
        role: String,
        /// Only a task with all of these tags (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Give a claimed task back to the queue (its owner, or the reviewer it is reserved for).
    Release {
        /// The workspace name.
        name: String,
        /// A one-line message saying why.
        #[arg(short, long)]
        message: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Give a task to another agent, who becomes its owner. The leader only.
    Reassign {
        /// The task.
        name: String,
        /// The agent that takes the task over.
        to: String,
        /// Hand the task to this leader too.
        #[arg(long, value_name = "LEADER")]
        lead: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show a task's brief, state and notes; with `--agent` and no name, that agent's tasks.
    Task {
        /// The task; with `--agent`, that agent's tasks if omitted.
        name: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Wait until workspaces are in review, approved, failed, merged or gone.
    ///
    /// Without names, waits for every active workspace that has a task state.
    /// Exit 124 when the timeout passes first.
    Wait {
        /// The workspaces to wait for; all active tasks when none.
        names: Vec<String>,
        /// Stop waiting after this long: a number with s, m or h (e.g. 90, 5m).
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<Duration>,
        /// Wait only for this state (merged and gone still end the wait).
        #[arg(long, value_parser = ["review", "approved", "failed"])]
        state: Option<String>,
        /// Only tasks with all of these tags (repeatable), when no names are given.
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what changed: claims, promotions, approvals, merges and more, oldest first.
    ///
    /// Without --since, the last 20. With --agent, only events about tasks that
    /// agent owns or reviews, and events it made. --json prints one event per
    /// line (JSON Lines). Each event has a number that only grows.
    Events {
        /// Only events after this number.
        #[arg(long, value_name = "N")]
        since: Option<u64>,
        /// Only events about this workspace.
        #[arg(long)]
        workspace: Option<String>,
        /// Only events of tasks this leader leads.
        #[arg(long, value_name = "LEADER")]
        leader: Option<String>,
        /// Only events of tasks with all of these tags (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Keep printing new events as they happen.
        #[arg(long)]
        follow: bool,
        /// With --follow: stop when this process ends (used by `shadow mcp`).
        #[arg(long, hide = true, value_name = "PID")]
        exit_with: Option<u32>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set or remove the tags of a workspace (`--add` and `--remove`, repeatable).
    Tag {
        /// The workspace name.
        name: String,
        /// A tag to add (repeatable).
        #[arg(long, value_name = "TAG")]
        add: Vec<String>,
        /// A tag to remove (repeatable).
        #[arg(long, value_name = "TAG")]
        remove: Vec<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Open a shell in a workspace. Scripts get its path printed instead.
    Checkout {
        /// The workspace to enter.
        name: String,
    },
    /// Print the workspace directory path (keep-alive: refreshes its heartbeat).
    ///
    /// Intended for scripts and agents: `cd "$(shadow path <name>)"`.
    Path {
        /// The workspace name.
        name: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Refresh a workspace's heartbeat without entering it.
    Touch {
        /// The workspace to keep alive.
        name: String,
    },
    /// List the workspaces and how many files each has changed.
    #[command(alias = "list")]
    Status {
        /// Only tasks with all of these tags (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Only tasks led by this leader.
        #[arg(long, value_name = "LEADER")]
        leader: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
        /// With `--json`: also the brief and the notes of each task.
        #[arg(long, requires = "json")]
        full: bool,
    },
    /// Show what a workspace changed since it was created.
    Diff {
        /// The workspace name.
        name: String,
        /// Print only the changed paths, as JSON.
        #[arg(long)]
        json: bool,
        /// Only the paths starting with this.
        #[arg(long, value_name = "PREFIX")]
        path: Option<String>,
    },
    /// Run a command in a workspace: `shadow exec <name> -- <command>`.
    Exec {
        /// The workspace name.
        name: String,
        /// Stop the command after this long: a number with s, m or h (e.g. 90, 5m).
        #[arg(long, value_parser = parse_duration)]
        timeout: Option<Duration>,
        /// Print the exit code and the captured output as JSON.
        #[arg(long)]
        json: bool,
        /// Stop the command when this process ends (used by `shadow mcp`).
        #[arg(long, hide = true, value_name = "PID")]
        exit_with: Option<u32>,
        /// The command and its arguments, after `--`.
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    /// Save the current files of the workspace (named, or the one you are in) as a checkpoint.
    Commit {
        /// The workspace; the current folder if omitted.
        name: Option<String>,
        /// What this checkpoint holds.
        #[arg(short, long)]
        message: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List checkpoints, or with `--ops` the operations (their ids are for `revert --op`).
    Log {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
        /// List operations instead of checkpoints.
        #[arg(long)]
        ops: bool,
    },
    /// Put a workspace's files back to a checkpoint (id from `shadow log`).
    ///
    /// The current files are saved as a checkpoint first.
    Restore {
        /// The checkpoint id, or a prefix of it.
        checkpoint: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Merge a workspace into the project, or two into a new workspace.
    ///
    /// One workspace merges into the project; several merge one after another
    /// (first come, first served with `--approved`); two with `--out` combine
    /// into a new workspace.
    ///
    /// On conflicts nothing is merged. Edit the staged files it names until no
    /// conflict markers are left, then run the same command again.
    Merge {
        /// One workspace promotes into the root; several promote in the order
        /// given; two with `--out` integrate into a new workspace.
        workspaces: Vec<String>,
        /// Name of the new workspace that two merged workspaces make.
        #[arg(long)]
        out: Option<String>,
        /// Show what the merge would do; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Merge a workspace that is still marked `working`.
        #[arg(long)]
        force: bool,
        /// Forget the pending conflicts of this merge and its staged files.
        #[arg(long)]
        abort: bool,
        /// Merge every approved task, first come, first served.
        #[arg(long)]
        approved: bool,
        /// Go on with the merge of several workspaces that stopped at a conflict.
        #[arg(long = "continue")]
        resume: bool,
        /// Run this shell command on the merged result first; a failure merges nothing.
        #[arg(long)]
        check: Option<String>,
        /// Stop the check after this long: a number with s, m or h (default 10m).
        #[arg(long, value_parser = parse_duration)]
        check_timeout: Option<Duration>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the conflicts of pending merges (`<a>+<b>` names an integration) and the
    /// sync conflicts of workspaces (kind `sync`).
    Conflicts {
        /// Only this workspace.
        name: Option<String>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Take one side's whole file for a conflict: `project` or a source workspace.
    ///
    /// Overwrites the staged file; run the merge again to apply it. For a sync conflict
    /// the sides are `workspace` (its own version) or `project`. `edited` keeps your own fix
    /// (the workspace file of a sync conflict, the staged file of a merge conflict).
    Resolve {
        /// The workspace (or `<a>+<b>`) with the conflict.
        name: String,
        /// The file, relative to the project.
        path: String,
        /// Whose version wins: `project` or a source workspace (`workspace` for a sync conflict),
        /// or `edited`.
        #[arg(long)]
        take: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Bring the project's changes since the workspace was made into it.
    ///
    /// Conflicts stay as markers in the workspace: resolve them, then merge.
    ///
    /// `--clean-only` syncs only when nothing conflicts (otherwise nothing changes);
    /// `--all` does that for every idle task. Use them at safe points, not while an agent edits.
    Sync {
        /// The workspace to sync (not needed with --all).
        name: Option<String>,
        /// Sync only if no file conflicts; otherwise change nothing.
        #[arg(long)]
        clean_only: bool,
        /// Clean-sync every active task that is idle and not in review.
        #[arg(long, conflicts_with_all = ["name", "clean_only"])]
        all: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Take back the latest merge of a workspace with a new merge. Unlike `undo`, it works after
    /// later syncs or merges; later changes to the same files are merged in, and overlaps are conflicts.
    Revert {
        /// The workspace (for a merge, sync or `--out` merge of it).
        name: Option<String>,
        /// The operation to take back, by id or a prefix of it (see `shadow log --ops`).
        #[arg(long, conflicts_with = "name")]
        op: Option<String>,
        /// Take back the newest sync of the workspace inside it, keeping later edits.
        #[arg(long, conflicts_with = "op")]
        sync: bool,
        /// Run this shell command on the reverted result first; a failure reverts nothing.
        #[arg(long)]
        check: Option<String>,
        /// Stop the check after this long: a number with s, m or h (default 10m).
        #[arg(long, value_parser = parse_duration)]
        check_timeout: Option<Duration>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a workspace without merging it. `undo` brings it back.
    Drop {
        /// The workspace to remove.
        name: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Roll back the latest new, commit, restore, merge or drop.
    Undo {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serve shadow to an agent over MCP (stdio): `--lead`, `--worker` or `--reviewer`, with `--agent`.
    ///
    /// `--chief` with `--agent` serves as the chief. Tools a role may not use are not listed.
    Mcp {
        /// A leader: lead tools for its own tasks.
        #[arg(long, conflicts_with_all = ["worker", "reviewer"])]
        lead: bool,
        /// A worker: claims and works on tasks.
        #[arg(long, conflicts_with = "reviewer")]
        worker: bool,
        /// A reviewer: claims tasks in review.
        #[arg(long)]
        reviewer: bool,
        /// Claim only tasks with all of these tags (repeatable).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
    },
}

impl Commands {
    /// Whether the command was run with `--json`; a failure then prints an error object.
    pub fn json(&self) -> bool {
        match self {
            Commands::Init { json, .. }
            | Commands::New { json, .. }
            | Commands::Promote { json, .. }
            | Commands::Approve { json, .. }
            | Commands::Demote { json, .. }
            | Commands::Fail { json, .. }
            | Commands::Claim { json, .. }
            | Commands::Release { json, .. }
            | Commands::Reassign { json, .. }
            | Commands::Task { json, .. }
            | Commands::Wait { json, .. }
            | Commands::Events { json, .. }
            | Commands::Tag { json, .. }
            | Commands::Path { json, .. }
            | Commands::Status { json, .. }
            | Commands::Diff { json, .. }
            | Commands::Exec { json, .. }
            | Commands::Commit { json, .. }
            | Commands::Log { json, .. }
            | Commands::Restore { json, .. }
            | Commands::Merge { json, .. }
            | Commands::Conflicts { json, .. }
            | Commands::Resolve { json, .. }
            | Commands::Sync { json, .. }
            | Commands::Revert { json, .. }
            | Commands::Drop { json, .. }
            | Commands::Undo { json } => *json,
            Commands::Checkout { .. } | Commands::Touch { .. } | Commands::Mcp { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_take_an_optional_unit() {
        assert_eq!(parse_duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7200)));
        for bad in ["5x", "", "s", "0", "-1", "1.5m"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }
}
