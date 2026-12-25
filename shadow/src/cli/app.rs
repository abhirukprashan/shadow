// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

use crate::engine::workspace::Seat;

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

// The options of each command. A doc comment on a struct would replace the help of its command.

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Also explain shadow to coding agents in the project's AGENTS.md.
    #[arg(long)]
    pub agents: bool,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct NewArgs {
    /// The workspace name.
    pub name: String,
    /// Start from another workspace instead of the project.
    #[arg(long)]
    pub parent: Option<String>,
    /// Who the workspace is for.
    #[arg(long)]
    pub owner: Option<String>,
    /// What the workspace is for.
    #[arg(short, long)]
    pub description: Option<String>,
    /// Mark it as an agent's task: it starts as `working` until `shadow promote`.
    #[arg(long)]
    pub task: bool,
    /// What the task is for: the brief its agents work from.
    #[arg(long, requires = "task", conflicts_with = "brief_file")]
    pub brief: Option<String>,
    /// Read the brief from a file (up to 64 KiB).
    #[arg(long, requires = "task", value_name = "PATH")]
    pub brief_file: Option<PathBuf>,
    /// Approvals needed before the task can merge.
    #[arg(long, requires = "task", value_parser = clap::value_parser!(u32).range(1..), default_value = "1")]
    pub reviews: u32,
    /// Tag the workspace (repeatable): `claim --tag` and `status --tag` select by tags.
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct PromoteArgs {
    /// The workspace; the current folder if omitted.
    pub name: Option<String>,
    /// A one-line message saying why.
    #[arg(short, long, visible_alias = "summary")]
    pub message: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ApproveArgs {
    /// The workspace name.
    pub name: String,
    /// A one-line message saying why.
    #[arg(short, long, visible_alias = "note")]
    pub message: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct DemoteArgs {
    /// The workspace name.
    pub name: String,
    /// A one-line message saying why.
    #[arg(short, long, visible_alias = "note")]
    pub message: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct FailArgs {
    /// The workspace; the current folder if omitted.
    pub name: Option<String>,
    /// A one-line message saying why.
    #[arg(short, long)]
    pub message: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ClaimArgs {
    /// Claim exactly this task instead of the oldest one.
    pub name: Option<String>,
    /// Claim as a `worker` (a task needing an owner) or a `reviewer` (a task in review).
    #[arg(long, value_enum, default_value = "worker")]
    pub role: Seat,
    /// Only a task with all of these tags (repeatable).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ReleaseArgs {
    /// The workspace name.
    pub name: String,
    /// A one-line message saying why.
    #[arg(short, long)]
    pub message: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ReassignArgs {
    /// The task.
    pub name: String,
    /// The agent that takes the task over.
    pub to: String,
    /// Hand the task to this leader too.
    #[arg(long, value_name = "LEADER")]
    pub lead: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct TaskArgs {
    /// The task; with `--agent`, that agent's tasks if omitted.
    pub name: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct WaitArgs {
    /// The workspaces to wait for; all active tasks when none.
    pub names: Vec<String>,
    /// Stop waiting after this long: a number with s, m or h (e.g. 90, 5m).
    #[arg(long, value_parser = parse_duration)]
    pub timeout: Option<Duration>,
    /// Wait only for this state (merged and gone still end the wait).
    #[arg(long, value_parser = ["review", "approved", "failed"])]
    pub state: Option<String>,
    /// Only tasks with all of these tags (repeatable), when no names are given.
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct EventsArgs {
    /// Only events after this number.
    #[arg(long, value_name = "N")]
    pub since: Option<u64>,
    /// Only events about this workspace.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Only events of tasks this leader leads.
    #[arg(long, value_name = "LEADER")]
    pub leader: Option<String>,
    /// Only events of tasks with all of these tags (repeatable).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Keep printing new events as they happen.
    #[arg(long)]
    pub follow: bool,
    /// With --follow: stop when this process ends (used by `shadow mcp`).
    #[arg(long, hide = true, value_name = "PID")]
    pub exit_with: Option<u32>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct TagArgs {
    /// The workspace name.
    pub name: String,
    /// A tag to add (repeatable).
    #[arg(long, value_name = "TAG")]
    pub add: Vec<String>,
    /// A tag to remove (repeatable).
    #[arg(long, value_name = "TAG")]
    pub remove: Vec<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct CheckoutArgs {
    /// The workspace to enter.
    pub name: String,
}

#[derive(Args, Debug)]
pub struct PathArgs {
    /// The workspace name.
    pub name: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct TouchArgs {
    /// The workspace to keep alive.
    pub name: String,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Only tasks with all of these tags (repeatable).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Only tasks led by this leader.
    #[arg(long, value_name = "LEADER")]
    pub leader: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
    /// With `--json`: also the brief and the notes of each task.
    #[arg(long, requires = "json")]
    pub full: bool,
}

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// The workspace name.
    pub name: String,
    /// Print only the changed paths, as JSON.
    #[arg(long)]
    pub json: bool,
    /// Only the paths starting with this.
    #[arg(long, value_name = "PREFIX")]
    pub path: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExecArgs {
    /// The workspace name.
    pub name: String,
    /// Stop the command after this long: a number with s, m or h (e.g. 90, 5m).
    #[arg(long, value_parser = parse_duration)]
    pub timeout: Option<Duration>,
    /// Print the exit code and the captured output as JSON.
    #[arg(long)]
    pub json: bool,
    /// Stop the command when this process ends (used by `shadow mcp`).
    #[arg(long, hide = true, value_name = "PID")]
    pub exit_with: Option<u32>,
    /// The command and its arguments, after `--`.
    #[arg(last = true)]
    pub cmd: Vec<String>,
}

#[derive(Args, Debug)]
pub struct CommitArgs {
    /// The workspace; the current folder if omitted.
    pub name: Option<String>,
    /// What this checkpoint holds.
    #[arg(short, long)]
    pub message: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct LogArgs {
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
    /// List operations instead of checkpoints.
    #[arg(long)]
    pub ops: bool,
}

#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// The checkpoint id, or a prefix of it.
    pub checkpoint: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ConflictsArgs {
    /// Only this workspace.
    pub name: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ResolveArgs {
    /// The workspace (or `<a>+<b>`) with the conflict.
    pub name: String,
    /// The file, relative to the project.
    pub path: String,
    /// Whose version wins: `project` or a source workspace (`workspace` for a sync conflict),
    /// or `edited`.
    #[arg(long)]
    pub take: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    /// The workspace to sync (not needed with --all).
    pub name: Option<String>,
    /// Sync only if no file conflicts; otherwise change nothing.
    #[arg(long)]
    pub clean_only: bool,
    /// Clean-sync every active task that is idle and not in review.
    #[arg(long, conflicts_with_all = ["name", "clean_only"])]
    pub all: bool,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct RevertArgs {
    /// The workspace (for a merge, sync or `--out` merge of it).
    pub name: Option<String>,
    /// The operation to take back, by id or a prefix of it (see `shadow log --ops`).
    #[arg(long, conflicts_with = "name")]
    pub op: Option<String>,
    /// Take back the newest sync of the workspace inside it, keeping later edits.
    #[arg(long, conflicts_with = "op")]
    pub sync: bool,
    /// Run this shell command on the reverted result first; a failure reverts nothing.
    #[arg(long)]
    pub check: Option<String>,
    /// Stop the check after this long: a number with s, m or h (default 10m).
    #[arg(long, value_parser = parse_duration)]
    pub check_timeout: Option<Duration>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct DropArgs {
    /// The workspace to remove.
    pub name: String,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct UndoArgs {
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct McpArgs {
    /// A leader: lead tools for its own tasks.
    #[arg(long, conflicts_with_all = ["worker", "reviewer"])]
    pub lead: bool,
    /// A worker: claims and works on tasks.
    #[arg(long, conflicts_with = "reviewer")]
    pub worker: bool,
    /// A reviewer: claims tasks in review.
    #[arg(long)]
    pub reviewer: bool,
    /// Claim only tasks with all of these tags (repeatable).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
}

#[derive(Args, Debug)]
pub struct MergeArgs {
    /// One workspace promotes into the root; several promote in the order
    /// given; two with `--out` integrate into a new workspace.
    pub workspaces: Vec<String>,
    /// Name of the new workspace that two merged workspaces make.
    #[arg(long)]
    pub out: Option<String>,
    /// Show what the merge would do; change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Merge a workspace that is still marked `working`.
    #[arg(long)]
    pub force: bool,
    /// Forget the pending conflicts of this merge and its staged files.
    #[arg(long)]
    pub abort: bool,
    /// Merge every approved task, first come, first served.
    #[arg(long)]
    pub approved: bool,
    /// Go on with the merge of several workspaces that stopped at a conflict.
    #[arg(long = "continue")]
    pub resume: bool,
    /// Run this shell command on the merged result first; a failure merges nothing.
    #[arg(long)]
    pub check: Option<String>,
    /// Stop the check after this long: a number with s, m or h (default 10m).
    #[arg(long, value_parser = parse_duration)]
    pub check_timeout: Option<Duration>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Set up shadow in the current folder.
    Init(InitArgs),
    /// Create a workspace: a separate copy of the project to work in.
    New(NewArgs),
    /// Hand a working task to review, with a one-line summary. Only its owner may.
    ///
    /// Without a name, the workspace containing the current folder is used.
    Promote(PromoteArgs),
    /// Approve a task in review as a reviewer who is not its owner.
    ///
    /// Once enough reviewers approve, the task is approved and can merge.
    Approve(ApproveArgs),
    /// Send a task in review back to working, with the reviewer's findings.
    Demote(DemoteArgs),
    /// Mark a task as failed. Only its owner may. Without a name, uses the current folder.
    Fail(FailArgs),
    /// Claim the oldest task that needs an owner (`worker`) or a review (`reviewer`).
    ///
    /// Exit 3 when there is nothing to claim. A reviewer gets a copy to test in.
    Claim(ClaimArgs),
    /// Give a claimed task back to the queue (its owner, or the reviewer it is reserved for).
    Release(ReleaseArgs),
    /// Give a task to another agent, who becomes its owner. The leader only.
    Reassign(ReassignArgs),
    /// Show a task's brief, state and notes; with `--agent` and no name, that agent's tasks.
    Task(TaskArgs),
    /// Wait until workspaces are in review, approved, failed, merged or gone.
    ///
    /// Without names, waits for every active workspace that has a task state.
    /// Exit 124 when the timeout passes first.
    Wait(WaitArgs),
    /// Show what changed: claims, promotions, approvals, merges and more, oldest first.
    ///
    /// Without --since, the last 20. With --agent, only events about tasks that
    /// agent owns or reviews, and events it made. --json prints one event per
    /// line (JSON Lines). Each event has a number that only grows.
    Events(EventsArgs),
    /// Set or remove the tags of a workspace (`--add` and `--remove`, repeatable).
    Tag(TagArgs),
    /// Open a shell in a workspace. Scripts get its path printed instead.
    Checkout(CheckoutArgs),
    /// Print the workspace directory path (keep-alive: refreshes its heartbeat).
    ///
    /// Intended for scripts and agents: `cd "$(shadow path <name>)"`.
    Path(PathArgs),
    /// Refresh a workspace's heartbeat without entering it.
    Touch(TouchArgs),
    /// List the workspaces and how many files each has changed.
    #[command(alias = "list")]
    Status(StatusArgs),
    /// Show what a workspace changed since it was created.
    Diff(DiffArgs),
    /// Run a command in a workspace: `shadow exec <name> -- <command>`.
    Exec(ExecArgs),
    /// Save the current files of the workspace (named, or the one you are in) as a checkpoint.
    Commit(CommitArgs),
    /// List checkpoints, or with `--ops` the operations (their ids are for `revert --op`).
    Log(LogArgs),
    /// Put a workspace's files back to a checkpoint (id from `shadow log`).
    ///
    /// The current files are saved as a checkpoint first.
    Restore(RestoreArgs),
    /// Merge a workspace into the project, or two into a new workspace.
    ///
    /// One workspace merges into the project; several merge one after another
    /// (first come, first served with `--approved`); two with `--out` combine
    /// into a new workspace.
    ///
    /// On conflicts nothing is merged. Edit the staged files it names until no
    /// conflict markers are left, then run the same command again.
    Merge(MergeArgs),
    /// List the conflicts of pending merges (`<a>+<b>` names an integration) and the
    /// sync conflicts of workspaces (kind `sync`).
    Conflicts(ConflictsArgs),
    /// Take one side's whole file for a conflict: `project` or a source workspace.
    ///
    /// Overwrites the staged file; run the merge again to apply it. For a sync conflict
    /// the sides are `workspace` (its own version) or `project`. `edited` keeps your own fix
    /// (the workspace file of a sync conflict, the staged file of a merge conflict).
    Resolve(ResolveArgs),
    /// Bring the project's changes since the workspace was made into it.
    ///
    /// Conflicts stay as markers in the workspace: resolve them, then merge.
    ///
    /// `--clean-only` syncs only when nothing conflicts (otherwise nothing changes);
    /// `--all` does that for every idle task. Use them at safe points, not while an agent edits.
    Sync(SyncArgs),
    /// Take back the latest merge of a workspace with a new merge. Unlike `undo`, it works after
    /// later syncs or merges; later changes to the same files are merged in, and overlaps are conflicts.
    Revert(RevertArgs),
    /// Remove a workspace without merging it. `undo` brings it back.
    Drop(DropArgs),
    /// Roll back the latest new, commit, restore, merge or drop.
    Undo(UndoArgs),
    /// Serve shadow to an agent over MCP (stdio): `--lead`, `--worker` or `--reviewer`, with `--agent`.
    ///
    /// `--chief` with `--agent` serves as the chief. Tools a role may not use are not listed.
    Mcp(McpArgs),
}

impl Commands {
    /// Whether the command was run with `--json`; a failure then prints an error object.
    pub fn json(&self) -> bool {
        match self {
            Commands::Init(args) => args.json,
            Commands::New(args) => args.json,
            Commands::Promote(args) => args.json,
            Commands::Approve(args) => args.json,
            Commands::Demote(args) => args.json,
            Commands::Fail(args) => args.json,
            Commands::Claim(args) => args.json,
            Commands::Release(args) => args.json,
            Commands::Reassign(args) => args.json,
            Commands::Task(args) => args.json,
            Commands::Wait(args) => args.json,
            Commands::Events(args) => args.json,
            Commands::Tag(args) => args.json,
            Commands::Path(args) => args.json,
            Commands::Status(args) => args.json,
            Commands::Diff(args) => args.json,
            Commands::Exec(args) => args.json,
            Commands::Commit(args) => args.json,
            Commands::Log(args) => args.json,
            Commands::Restore(args) => args.json,
            Commands::Conflicts(args) => args.json,
            Commands::Resolve(args) => args.json,
            Commands::Sync(args) => args.json,
            Commands::Revert(args) => args.json,
            Commands::Drop(args) => args.json,
            Commands::Undo(args) => args.json,
            Commands::Merge(args) => args.json,
            Commands::Checkout(_) | Commands::Touch(_) | Commands::Mcp(_) => false,
        }
    }
}

#[cfg(test)]
mod tests;
