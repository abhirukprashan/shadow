// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use crate::cli::app::Commands;
use crate::cli::process::{
    alive, checkout_command, find_program, ignore_ctrl_c, kill_tree, shell_path,
};
use crate::cli::queue::*;
use crate::co_w::cargo::reuse_dependencies;
use crate::engine::heartbeat::Heartbeat;
use crate::engine::snapshot::{Blob, ChangeKind, workspace_changes, workspace_changes_quick};
use crate::engine::workspace::{
    BASELINE_DIR, Engine, MAX_TAGS, agent_name, check_lead, check_lead_or_owner, check_unfrozen,
    review_copy_name, same, validate_tag,
};
use crate::merger::conflicts::{self, CleanSync};
use crate::merger::diff3::{as_text, compare};
use crate::storage::db::Db;
use crate::storage::models::{Commit, Details, Event, TaskState, Workspace, WorkspaceStatus};
use crate::utils::fs::canonicalize;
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

/// Warn when creating a workspace would clone more than this many bytes.
/// Reflink filesystems share blocks (cheap), but copy-fallback filesystems
/// pay the full cost — plus a pristine baseline copy — per workspace.
const WARN_TREE_BYTES: u64 = 1 << 30; // 1 GiB

/// Warn when creating a workspace would clone more than this many files.
/// Tiny-file trees (e.g. huge `src/` checkouts) are slow to walk and copy
/// even when their byte size looks modest.
const WARN_TREE_FILES: u64 = 50_000;

pub fn handle_command(cmd: Commands, agent: Option<String>, chief: bool) -> Result<()> {
    // A missing flag or variable means no agent; an empty one is a mistake.
    let agent = agent
        .or_else(|| env::var("SHADOW_AGENT").ok())
        .map(|a| {
            anyhow::ensure!(!a.is_empty(), "the agent name is empty");
            agent_name(&a)
        })
        .transpose()?;
    let agent = agent.as_deref();
    let chief = chief || env::var("SHADOW_CHIEF").is_ok_and(|v| v == "1");
    let cwd = env::current_dir()?;
    // Only `init`/`new` may bootstrap an engine layout in the current
    // directory; every other command must find an existing project, so a
    // stray invocation from e.g. `/tmp` can no longer litter a fresh
    // `.shadow/` tree into an unrelated directory.
    let engine = match &cmd {
        Commands::Init { .. } | Commands::New { .. } => Engine::open_discovered(&cwd)?,
        _ => {
            let root = Engine::discover(&cwd).ok_or_else(|| {
                anyhow::anyhow!(
                    "not inside a shadow project (no .shadow metadata found in this or any \
                     parent directory); run `shadow init` first"
                )
            })?;
            Engine::open(&root)?
        }
    };
    let engine = engine.acting_as(agent, chief);
    // Windows does not move a directory that is some program's current one, and
    // a merge or drop may be run from inside the workspace.
    env::set_current_dir(engine.root())?;
    if let Some(name) = engine.recovered() {
        eprintln!(
            "{} an interrupted merge of '{name}' was rolled back; the project and the workspace \
             are as they were before it",
            "!".yellow()
        );
        if matches!(cmd, Commands::Undo { .. }) {
            if cmd.json() {
                println!("{}", json!({"recovered": name}));
            }
            return Ok(());
        }
    }

    match cmd {
        Commands::Init { agents, json } => cmd_init(&engine, agents, json),
        Commands::New {
            name,
            parent,
            owner,
            description,
            task,
            brief,
            brief_file,
            reviews,
            tags,
            json,
        } => {
            let brief = match brief_file {
                Some(path) => Some(
                    std::fs::read_to_string(&path)
                        .with_context(|| format!("reading {}", path.display()))?,
                ),
                None => brief,
            };
            let details = Details {
                owner,
                description,
                state: task.then_some(TaskState::Working),
                brief,
                reviews,
                review_of: None,
                leader: if task {
                    agent.map(str::to_string)
                } else {
                    None
                },
                tags: tag_list(&tags)?,
                ..Details::default()
            };
            cmd_new(&engine, &name, parent.as_deref(), &details, json)
        }
        Commands::Promote {
            name,
            message,
            json,
        } => {
            let ws = named_or_here(&engine, &cwd, name.as_deref())?;
            let ws = engine.promote(&ws, agent, &message)?;
            if json {
                print_step(&ws, &message, json);
                return Ok(());
            }
            let files: Vec<String> = workspace_changes(Path::new(&ws.path))?
                .into_iter()
                .map(|c| c.path)
                .collect();
            let listed = match files.is_empty() {
                true => String::new(),
                false => format!(" ({})", files.join(", ")),
            };
            println!(
                "{} '{}' is in review: {} file(s){listed}; a reviewer takes it with `shadow claim --role reviewer`",
                "✓".green(),
                ws.name,
                files.len()
            );
            Ok(())
        }
        Commands::Approve {
            name,
            message,
            json,
        } => {
            let ws = engine.find(&name)?;
            let ws = engine.approve(&ws, agent, &message)?;
            print_step(&ws, &message, json);
            Ok(())
        }
        Commands::Demote {
            name,
            message,
            json,
        } => {
            let ws = engine.find(&name)?;
            if !same(ws.reviewer.as_deref(), agent.unwrap_or_default()) {
                check_lead(&ws, agent, chief)?;
            }
            let ws = engine.demote(&ws, agent, &message)?;
            print_step(&ws, &message, json);
            Ok(())
        }
        Commands::Fail {
            name,
            message,
            json,
        } => {
            let ws = named_or_here(&engine, &cwd, name.as_deref())?;
            let ws = engine.fail(&ws, agent, &message)?;
            print_step(&ws, &message, json);
            Ok(())
        }
        Commands::Claim {
            name,
            role,
            tags,
            json,
        } => cmd_claim(
            &engine,
            agent,
            name.as_deref(),
            &role,
            &tag_list(&tags)?,
            json,
        ),
        Commands::Release {
            name,
            message,
            json,
        } => {
            let agent = agent.context("release needs --agent <name>")?;
            let ws = engine.find(&name)?;
            let ws = engine.release(&ws, agent, &message)?;
            if json {
                println!(
                    "{}",
                    json!({"name": ws.name, "state": ws.state.map(TaskState::as_str), "message": message})
                );
            } else {
                println!("{} released '{}': {message}", "✓".green(), ws.name);
            }
            Ok(())
        }
        Commands::Reassign {
            name,
            to,
            lead,
            json,
        } => {
            let ws = engine.find(&name)?;
            check_lead(&ws, agent, chief)?;
            let ws = engine.reassign(&ws, agent, &to, lead.as_deref())?;
            if json {
                println!("{}", json!({"name": ws.name, "owner": to}));
            } else {
                println!("{} '{}' is now owned by '{to}'", "✓".green(), ws.name);
            }
            Ok(())
        }
        Commands::Events {
            since,
            workspace,
            leader,
            tags,
            follow,
            exit_with,
            json,
        } => {
            let filter = EventFilter {
                workspace,
                agent: agent.map(str::to_string),
                leader,
                tags: tag_list(&tags)?,
            };
            cmd_events(engine, since, &filter, follow, exit_with, json)
        }
        Commands::Task { name, json } => cmd_task(&engine, name.as_deref(), agent, json),
        Commands::Wait {
            names,
            timeout,
            state,
            tags,
            json,
        } => {
            let only = state.and_then(|s| {
                [TaskState::Review, TaskState::Approved, TaskState::Failed]
                    .into_iter()
                    .find(|t| t.as_str() == s)
            });
            cmd_wait(engine, &names, timeout, only, json, &tag_list(&tags)?)
        }
        Commands::Tag {
            name,
            add,
            remove,
            json,
        } => cmd_tag(&engine, &name, &add, &remove, agent, chief, json),
        Commands::Checkout { name } => cmd_checkout(engine, &name),
        Commands::Path { name, json } => cmd_path(&engine, &name, json),
        Commands::Touch { name } => cmd_touch(&engine, &name),
        Commands::Status {
            json,
            full,
            tags,
            leader,
        } => cmd_status(engine, json, full, &tag_list(&tags)?, leader.as_deref()),
        Commands::Diff { name, json, path } => cmd_diff(engine, &name, json, path.as_deref()),
        Commands::Exec {
            name,
            timeout,
            json,
            exit_with,
            cmd,
        } => cmd_exec(engine, &name, timeout, json, exit_with, cmd),
        Commands::Commit {
            name,
            message,
            json,
        } => {
            let ws = named_or_here(&engine, &cwd, name.as_deref())?;
            cmd_commit(&engine, &ws, agent, &message, json)
        }
        Commands::Log { json, ops } => cmd_log(&engine, json, ops),
        Commands::Restore { checkpoint, json } => cmd_restore(&engine, &checkpoint, json),
        Commands::Merge {
            workspaces,
            out,
            dry_run,
            force,
            abort,
            approved,
            resume,
            check,
            check_timeout,
            json,
        } => cmd_merge(
            &engine,
            &workspaces,
            out.as_deref(),
            dry_run,
            force,
            abort,
            approved,
            resume,
            check.as_deref(),
            check_timeout.unwrap_or(Duration::from_secs(600)),
            json,
            agent,
            chief,
        ),
        Commands::Conflicts { name, json } => cmd_conflicts(&engine, name.as_deref(), json),
        Commands::Sync {
            name,
            clean_only,
            all,
            json,
        } => cmd_sync(
            &engine,
            name.as_deref(),
            clean_only,
            all,
            json,
            agent,
            chief,
        ),
        Commands::Revert {
            name,
            op,
            sync,
            check,
            check_timeout,
            json,
        } => {
            let target = match (&name, &op) {
                (Some(name), _) => name.clone(),
                (None, Some(prefix)) => conflicts::op_workspace(&engine, prefix)?,
                (None, None) => anyhow::bail!("name a workspace, or give --op <id>"),
            };
            // A revert copy is internal and has no lead: only a listed workspace has one to check.
            if let Ok(ws) = latest_record(&engine, &target) {
                check_lead(&ws, agent, chief)?;
            }
            let opts = RevertArgs {
                name: name.as_deref(),
                op: op.as_deref(),
                sync,
                check: check.as_deref(),
                timeout: check_timeout,
                json,
            };
            cmd_revert(&engine, &opts)
        }
        Commands::Resolve {
            name,
            path,
            take,
            json,
        } => {
            // A merge of two workspaces is keyed `a+b`.
            for part in name.split('+') {
                check_lead_or_owner(&engine.find(part)?, agent, chief)?;
            }
            crate::merger::conflicts::take_side(&engine, &name, &path, &take)?;
            if json {
                println!("{}", json!({"name": name, "path": path, "take": take}));
            } else if take == "edited" {
                println!("{} kept your edited '{path}'", "✓".green());
            } else {
                println!("{} staged '{path}' now holds {take}'s version", "✓".green());
            }
            Ok(())
        }
        Commands::Drop { name, json } => {
            check_lead(&engine.find(&name)?, agent, chief)?;
            cmd_drop(&engine, &name, json)
        }
        Commands::Undo { json } => cmd_undo(&engine, json),
        Commands::Mcp { .. } => anyhow::bail!("shadow mcp is served before the project is opened"),
    }
}

/// The section about shadow in a project's AGENTS.md.
const AGENTS: &str = include_str!("agents.md");

fn write_agents_md(root: &Path, json: bool) -> Result<()> {
    let path = root.join("AGENTS.md");
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    // Replace an earlier section, or add one at the end.
    let (start, end) = ("<!-- shadow:start -->", "<!-- shadow:end -->");
    let old = text
        .find(start)
        .and_then(|from| Some(from..from + text[from..].find(end)? + end.len()));
    match old {
        Some(range) => text.replace_range(range, AGENTS.trim_end()),
        None => {
            if !text.is_empty() {
                text = format!("{}\n\n", text.trim_end());
            }
            text.push_str(AGENTS);
        }
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    if !json {
        println!("{} explained shadow in {}", "✓".green(), path.display());
    }
    Ok(())
}

fn cmd_init(engine: &Engine, agents: bool, json: bool) -> Result<()> {
    if agents {
        write_agents_md(engine.root(), json)?;
    }
    let fs_name = engine.fs_name();
    if json {
        let reflinks = !crate::co_w::fs_utils::is_problematic_fs(fs_name);
        println!(
            "{}",
            json!({"root": engine.root().display().to_string(), "metadata": engine.db_path().display().to_string(), "filesystem": fs_name, "reflinks": reflinks})
        );
        return Ok(());
    }
    println!("{} initialized shadow metadata", "✓".green());
    println!("  root:       {}", engine.root().display());
    println!("  metadata:   {}", engine.db_path().display());
    println!("  filesystem: {fs_name}");

    if crate::co_w::fs_utils::is_problematic_fs(fs_name) {
        println!(
            "  {} filesystem '{}' does not support native CoW reflinks; \
             workspaces will be full copies",
            "!".yellow(),
            fs_name
        );
    } else {
        println!("  {} native reflink CoW available", "✓".green());
    }
    if let Some(one_drive) = env::var_os("OneDrive")
        && let Ok(one_drive) = canonicalize(Path::new(&one_drive))
        && canonicalize(engine.root())?.starts_with(one_drive)
    {
        println!(
            "  {} this project is inside OneDrive, which may upload every workspace and \
             lock files while doing so; a folder outside OneDrive works better",
            "!".yellow()
        );
    }
    Ok(())
}

fn cmd_new(
    engine: &Engine,
    name: &str,
    parent: Option<&str>,
    details: &Details,
    json: bool,
) -> Result<()> {
    warn_if_large(engine);
    let ws = engine.create_with(name, parent, details, |_| Ok(()))?;
    if json {
        println!(
            "{}",
            json!({"name": ws.name, "path": ws.path, "parent": parent, "owner": ws.owner, "description": ws.description})
        );
        return Ok(());
    }
    let lineage = describe_lineage(&engine.list().unwrap_or_default(), &ws);
    println!("{} created workspace '{}' ({})", "✓".green(), name, lineage);
    println!("  path: {}", ws.path);
    Ok(())
}

/// The workspace `name`, or the one the current folder is in.
fn named_or_here(engine: &Engine, cwd: &Path, name: Option<&str>) -> Result<Workspace> {
    match name {
        Some(name) => engine.find(name),
        None => engine.find_by_path(cwd),
    }
}

/// Say what a step on a task left it as.
fn print_step(ws: &Workspace, text: &str, json: bool) {
    if json {
        println!(
            "{}",
            json!({"name": ws.name, "state": ws.state.map(TaskState::as_str), "message": text})
        );
        return;
    }
    let state = match ws.state {
        Some(TaskState::Review) => "in review",
        s => s.map_or("", TaskState::as_str),
    };
    println!("{} '{}' is {state}: {text}", "✓".green(), ws.name);
}

fn cmd_claim(
    engine: &Engine,
    agent: Option<&str>,
    name: Option<&str>,
    role: &str,
    tags: &[String],
    json: bool,
) -> Result<()> {
    let agent = agent.context("claim needs --agent <name> (or SHADOW_AGENT)")?;
    let reviewer = role == "reviewer";
    let only = name.map(|n| engine.find(n)).transpose()?;
    let Some(ws) = engine.claim(agent, reviewer, tags, only.as_ref().map(|w| w.id))? else {
        if let Some(w) = only {
            anyhow::bail!(
                "'{}' cannot be claimed as {role} by {agent}: it must be a task open for that role \
                 and have every requested tag (see `shadow task {}`)",
                w.name,
                w.name
            );
        }
        if json {
            exit_json("nothing to claim", 3);
        }
        eprintln!("nothing to claim");
        std::process::exit(3);
    };
    let copy = reviewer
        .then(|| engine.find(&review_copy_name(&ws.name, agent)))
        .transpose()?;
    let path = copy.as_ref().map_or(ws.path.clone(), |c| c.path.clone());
    let review = copy.map(|c| c.name);
    // Catch up with the project; a claim still succeeds when the task cannot sync now.
    let catch_up = if reviewer {
        None
    } else {
        Some(crate::merger::conflicts::sync_clean(engine, &ws.name))
    };
    let (synced, needs_sync) = match catch_up {
        Some(Ok(CleanSync::Updated(files))) => (files, Vec::new()),
        Some(Ok(CleanSync::Conflicts(paths))) => (Vec::new(), paths),
        Some(Err(e)) => (Vec::new(), vec![format!("{e:#}")]),
        None => (Vec::new(), Vec::new()),
    };
    if json {
        println!(
            "{}",
            json!({"name": ws.name, "role": role, "path": path, "review": review, "brief": ws.brief, "synced": synced, "needs_sync": needs_sync})
        );
        return Ok(());
    }
    println!("{} claimed '{}' as {role}", "✓".green(), ws.name);
    match &review {
        Some(name) => println!("  review copy: {name} ({path})"),
        None => println!("  path: {path}"),
    }
    if let Some(brief) = &ws.brief {
        println!("  brief: {brief}");
    }
    if review.is_none() {
        println!(
            "  note: git does not work in a workspace on purpose; use `shadow diff {}`. \
             Never edit or commit .shadow-baseline*, .shadow-artifacts or .shadow-lock: Shadow's own.",
            ws.name
        );
    }
    if !synced.is_empty() {
        println!(
            "  brought in {} change(s) from the project: {}",
            synced.len(),
            synced.join(", ")
        );
    }
    if !needs_sync.is_empty() {
        println!(
            "  conflicts with the project (run `shadow sync {}`): {}",
            ws.name,
            needs_sync.join(", ")
        );
    }
    Ok(())
}

/// The role `agent` plays in `ws`, if it owns or reviews it.
fn role_of(ws: &Workspace, agent: &str) -> Option<&'static str> {
    if crate::engine::workspace::same(ws.owner.as_deref(), agent) {
        Some("owner")
    } else if crate::engine::workspace::same(ws.reviewer.as_deref(), agent) {
        Some("reviewer")
    } else {
        None
    }
}

fn cmd_task(engine: &Engine, name: Option<&str>, agent: Option<&str>, json: bool) -> Result<()> {
    let Some(name) = name else {
        let agent = agent.context("name a task, or give --agent <name> to list its tasks")?;
        let mine: Vec<(Workspace, &str)> = engine
            .list()?
            .into_iter()
            .filter(|w| w.status == WorkspaceStatus::Active)
            .filter_map(|w| role_of(&w, agent).map(|role| (w, role)))
            .collect();
        if json {
            let rows: Vec<_> = mine
                .iter()
                .map(|(w, role)| json!({"name": w.name, "state": w.state.map(TaskState::as_str), "role": role}))
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
        } else {
            for (w, role) in &mine {
                let state = w.state.map_or("no task", TaskState::as_str);
                println!("{}: {role}, {state}", w.name);
            }
        }
        return Ok(());
    };
    let ws = engine.find(name)?;
    let role = agent.and_then(|a| role_of(&ws, a));
    let state = ws.state.map(TaskState::as_str);
    if json {
        let row = json!({
            "name": ws.name,
            "state": state,
            "owner": ws.owner,
            "reviewer": ws.reviewer,
            "approvals": ws.approvals,
            "reviews": ws.reviews_needed(),
            "brief": ws.brief,
            "notes": ws.notes,
            "role": role,
            "leader": ws.leader,
            "tags": ws.tags,
        });
        println!("{}", serde_json::to_string_pretty(&row)?);
        return Ok(());
    }
    println!("{} [{}]", ws.name.bold(), state.unwrap_or("no task"));
    if let Some(owner) = &ws.owner {
        println!("  owner: {owner}");
    }
    if let Some(reviewer) = &ws.reviewer {
        println!("  reviewer: {reviewer}");
    }
    if let Some(lead) = &ws.leader {
        println!("  lead: {lead}");
    }
    if !ws.tags.is_empty() {
        println!("  tags: {}", ws.tags.join(", "));
    }
    if let Some(brief) = &ws.brief {
        println!("  brief: {brief}");
    }
    for note in &ws.notes {
        let by = note.by.as_deref().unwrap_or("leader");
        println!("  {by}: {} {}", note.action, note.text);
    }
    Ok(())
}

/// Whether a task in `state` has got as far as `want`; approval also meets review.
fn reached(state: TaskState, want: TaskState) -> bool {
    state == want || (want == TaskState::Review && state == TaskState::Approved)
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

/// The newest record named `name`, a merged one included.
fn latest_record(engine: &Engine, name: &str) -> Result<Workspace> {
    engine
        .list()?
        .into_iter()
        .filter(|w| w.name == name)
        .max_by_key(|w| w.created_at)
        .with_context(|| format!("workspace '{name}' not found"))
}

/// Whether a task has all of `tags` and, when given, is led by `leader`.
fn selected(ws: &Workspace, tags: &[String], leader: Option<&str>) -> bool {
    tags.iter().all(|t| ws.tags.contains(t)) && leader.is_none_or(|l| same(ws.leader.as_deref(), l))
}

/// The leader and tags of a task, after its name in `status`.
fn lead_note(ws: &Workspace) -> String {
    let mut note = String::new();
    if let Some(lead) = &ws.leader {
        note += &format!(" lead: {lead}");
    }
    if !ws.tags.is_empty() {
        note += &format!(" tags: {}", ws.tags.join(", "));
    }
    note
}

/// Tag or untag a workspace. Its leader (or the chief) only.
fn cmd_tag(
    engine: &Engine,
    name: &str,
    add: &[String],
    remove: &[String],
    agent: Option<&str>,
    chief: bool,
    json: bool,
) -> Result<()> {
    let ws = engine.find(name)?;
    check_lead(&ws, agent, chief)?;
    let add = tag_list(add)?;
    let ws = engine.tag(&ws, agent, &add, remove)?;
    if json {
        println!("{}", json!({"name": ws.name, "tags": ws.tags}));
    } else {
        println!("{} '{}' tags: {}", "✓".green(), ws.name, ws.tags.join(", "));
    }
    Ok(())
}

/// What `events` keeps: one workspace, one agent's view, a leader's tasks, some tags.
#[derive(Default)]
struct EventFilter {
    workspace: Option<String>,
    agent: Option<String>,
    leader: Option<String>,
    tags: Vec<String>,
}

/// Whether `e` passes `f`. An agent sees the events of tasks it owns or reviews, and its own.
fn event_wanted(e: &Event, tasks: &[Workspace], f: &EventFilter) -> bool {
    if f.workspace.as_deref().is_some_and(|w| w != e.workspace) {
        return false;
    }
    if f.leader
        .as_deref()
        .is_some_and(|l| !same(e.leader.as_deref(), l))
    {
        return false;
    }
    if !f.tags.iter().all(|t| e.tags.contains(t)) {
        return false;
    }
    let Some(agent) = f.agent.as_deref() else {
        return true;
    };
    same(e.by.as_deref(), agent)
        || same(e.owner.as_deref(), agent)
        || same(e.reviewer.as_deref(), agent)
        || tasks.iter().any(|t| {
            t.name == e.workspace
                && (same(t.owner.as_deref(), agent) || same(t.reviewer.as_deref(), agent))
        })
}

/// Print the events after `since` (default: the last 20). With `follow`, keep printing.
///
/// The database is opened only for each read: between reads it is released, and
/// the published event number (`events.seq`) says when there is something new.
fn cmd_events(
    engine: Engine,
    since: Option<u64>,
    filter: &EventFilter,
    follow: bool,
    exit_with: Option<u32>,
    json: bool,
) -> Result<()> {
    let db_path = engine.db_path().to_path_buf();
    let mut seen = since.unwrap_or(0);
    drop(engine);
    // Without --since, the last 20 events that pass the filters.
    let mut first = since.is_none();
    loop {
        // Read before the events, so an event written meanwhile is never missed.
        let published = Db::published_seq(&db_path);
        let db = Db::open(&db_path)?;
        let tasks = db.workspaces()?;
        let mut gap = None;
        let wanted: Vec<Event> = if std::mem::take(&mut first) {
            // Without --since: walk back from the newest event until 20 match.
            let (newest, found) = db.newest_events(20, |e| event_wanted(e, &tasks, filter))?;
            seen = newest;
            found
        } else {
            let events = db.events_after(seen)?;
            // Events older than the oldest kept one were pruned: say so.
            gap = events.first().map(|e| e.seq).filter(|&s| s > seen + 1);
            seen = events.last().map_or(seen, |e| e.seq);
            events
                .into_iter()
                .filter(|e| event_wanted(e, &tasks, filter))
                .collect()
        };
        drop(db);
        if let (Some(oldest), true) = (gap, json) {
            println!("{}", serde_json::json!({"gap": true, "oldest": oldest}));
        } else if let Some(oldest) = gap {
            println!("gap: events before #{oldest} were pruned");
        }
        for e in &wanted {
            if json {
                println!("{}", serde_json::to_string(e)?);
            } else {
                let by =
                    e.by.as_deref()
                        .map(|b| format!(" by {b}"))
                        .unwrap_or_default();
                let text = if e.text.is_empty() {
                    String::new()
                } else {
                    format!(": {}", e.text)
                };
                println!(
                    "#{:<5} {} {:<10} {}{by}{text}",
                    e.seq,
                    e.at.format("%Y-%m-%d %H:%M:%SZ"),
                    e.kind,
                    e.workspace
                );
            }
        }
        if !follow {
            return Ok(());
        }
        // Every 10th poll the database is read anyway, in case a publish failed.
        let mut polls = 0u32;
        while Db::published_seq(&db_path) == published {
            if exit_with.is_some_and(|pid| !alive(pid)) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(1));
            polls += 1;
            if polls.is_multiple_of(10) {
                break;
            }
        }
    }
}

/// Wait until the watched workspaces are in review, approved, failed, merged or gone.
///
/// Holds no database between polls, so other commands run meanwhile.
fn cmd_wait(
    engine: Engine,
    names: &[String],
    timeout: Option<Duration>,
    only: Option<TaskState>,
    json: bool,
    tags: &[String],
) -> Result<()> {
    let root = engine.root().to_path_buf();
    let watched: Vec<(Uuid, String)> = if names.is_empty() {
        let found: Vec<_> = engine
            .list()?
            .into_iter()
            .filter(|w| {
                w.status == WorkspaceStatus::Active && w.state.is_some() && selected(w, tags, None)
            })
            .map(|w| (w.id, w.name))
            .collect();
        if found.is_empty() {
            anyhow::bail!(
                "no workspace has a task state; start one with `shadow new <name> --task`"
            );
        }
        found
    } else {
        let mut found = Vec::new();
        for name in names {
            // A workspace merged before the wait started has finished too.
            let ws = match engine.find(name) {
                Ok(ws) => ws,
                Err(e) => engine.merged_record(name)?.ok_or(e)?,
            };
            found.push((ws.id, ws.name));
        }
        found
    };
    drop(engine);

    let start = Instant::now();
    let db_path = root.join(".shadow/metadata.redb");
    let mut published = None;
    let mut all = Vec::new();
    let mut polls = 0u32;
    loop {
        // Reopened only when a change was published (or every 10th poll, in case a publish was lost):
        // a waiting command must not lock out the others.
        let now = Db::published_seq(&db_path);
        if published != Some(now) || polls.is_multiple_of(10) {
            published = Some(now);
            all = Engine::open(&root)?.list()?;
        }
        polls += 1;
        let mut finished = Vec::new();
        let mut pending = Vec::new();
        for (id, name) in &watched {
            let state = match all.iter().find(|w| w.id == *id) {
                None => Some(("gone", None)),
                Some(ws) if ws.status == WorkspaceStatus::Merged => Some(("merged", None)),
                Some(ws) if !Path::new(&ws.path).exists() => Some(("gone", None)),
                Some(ws) => match ws.state {
                    Some(s) if s != TaskState::Working && only.is_none_or(|o| reached(s, o)) => {
                        Some((s.as_str(), ws.summary.clone()))
                    }
                    _ => None,
                },
            };
            match state {
                Some((state, summary)) => {
                    let changed = all.iter().find(|w| w.id == *id).and_then(changed_files);
                    finished.push(json!({"name": name, "state": state, "summary": summary, "changed_files": changed}));
                }
                None => pending.push(name.clone()),
            }
        }
        if !finished.is_empty() {
            if json {
                println!("{}", serde_json::to_string_pretty(&finished)?);
            } else {
                for f in &finished {
                    let summary = f["summary"]
                        .as_str()
                        .map(|s| format!(" — {s}"))
                        .unwrap_or_default();
                    println!(
                        "{}: {}{summary}",
                        f["name"].as_str().unwrap_or_default(),
                        f["state"].as_str().unwrap_or_default()
                    );
                }
            }
            return Ok(());
        }
        if timeout.is_some_and(|t| start.elapsed() >= t) {
            let still = format!("still working: {}", pending.join(", "));
            if json {
                exit_json(&still, 124);
            }
            eprintln!("{still}");
            std::process::exit(124);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Names a workspace's task state after the name in `status`, e.g. ` done: summary`.
fn state_note(ws: &Workspace) -> String {
    let Some(state) = ws.state else {
        return String::new();
    };
    let approvals = match state {
        TaskState::Review | TaskState::Approved => {
            format!(" approvals {}/{}", ws.approvals.len(), ws.reviews_needed())
        }
        _ => String::new(),
    };
    let age = ws
        .state_at
        .map_or(String::new(), |t| format!(" {}", humanize_age(t)));
    let text = ws
        .summary
        .as_ref()
        .map_or(String::new(), |s| format!(": {}", shorten(s, 60)));
    format!(" {}{approvals}{age}{text}", state.as_str())
}

fn cmd_checkout(engine: Engine, name: &str) -> Result<()> {
    let ws = engine.find(name)?;
    check_unfrozen(&ws)?;
    let ws_path = Path::new(&ws.path);

    // Non-interactive contexts (scripts, CI, AI agents) cannot use an
    // interactive subshell: print the path so callers can `cd` themselves,
    // and keep the workspace heartbeat alive while they work.
    if !std::io::stdin().is_terminal() {
        engine.touch_workspace(&ws)?;
        println!("{}", ws.path);
        eprintln!(
            "{} non-interactive checkout: workspace path printed; \
             heartbeats refresh while you work via `shadow touch '{name}'`",
            "!".yellow(),
        );
        return Ok(());
    }

    // The open database locks out every other shadow process, so release it
    // before handing over to the shell.
    let _busy = engine.hold(&ws)?;
    drop(engine);

    let shell = shell_path();
    println!(
        "{} entering workspace '{}' ({}) — type 'exit' to return to the project root",
        "➜".cyan(),
        name,
        ws_path.display()
    );
    // Keep the heartbeat fresh for the whole subshell session so long-lived
    // checkouts never look idle.
    let _guard = Heartbeat::new(ws_path).start_refresher();
    ignore_ctrl_c();
    let status = checkout_command(&shell, ws_path)
        .status()
        .with_context(|| format!("failed to spawn shell '{shell}'"))?;
    if !status.success() {
        eprintln!("{} shell exited with status {status}", "!".yellow());
    }
    Ok(())
}

fn cmd_path(engine: &Engine, name: &str, json: bool) -> Result<()> {
    let ws = engine.find(name)?;
    // Acting as a keep-alive: every path resolution refreshes the heartbeat,
    // so scripts/agents that poll `shadow path` keep the workspace active.
    engine.touch_workspace(&ws)?;
    if json {
        println!("{}", json!({"name": ws.name, "path": ws.path}));
    } else {
        println!("{}", ws.path);
    }
    Ok(())
}

/// Print a failure as the JSON object `--json` promises, then exit with `code`.
fn exit_json(message: &str, code: i32) -> ! {
    println!("{}", json!({"error": message, "code": code}));
    std::process::exit(code)
}

fn cmd_touch(engine: &Engine, name: &str) -> Result<()> {
    engine.touch(name)?;
    Ok(())
}

/// How many merged workspaces `status` lists.
const MERGED_SHOWN: usize = 5;

/// The workspaces `status` lists: merged ones beyond the newest `MERGED_SHOWN` are left out.
fn shown_workspaces(workspaces: &[Workspace]) -> Vec<&Workspace> {
    let merged = |ws: &&Workspace| ws.status == WorkspaceStatus::Merged;
    let hidden = workspaces
        .iter()
        .filter(merged)
        .count()
        .saturating_sub(MERGED_SHOWN);
    let mut to_hide = hidden;
    workspaces
        .iter()
        .filter(|ws| {
            let hide = merged(ws) && to_hide > 0;
            to_hide -= hide as usize;
            !hide
        })
        .collect()
}

/// When the newest merge into the project happened.
fn last_project_merge(engine: &Engine) -> Result<Option<DateTime<Utc>>> {
    Ok(engine
        .db()
        .operations()?
        .iter()
        .filter(|op| op.operation == "promotion-merge")
        .map(|op| op.timestamp)
        .max())
}

/// A task is behind when the project merged after it was made and after its last sync.
fn behind(ws: &Workspace, last_merge: Option<DateTime<Utc>>) -> bool {
    // Only a live task can fall behind: review and internal copies are not synced.
    ws.status == WorkspaceStatus::Active
        && !ws.internal
        && ws.review_of.is_none()
        && last_merge.is_some_and(|t| t > ws.created_at && ws.synced_at.is_none_or(|s| t > s))
}

fn cmd_status(
    engine: Engine,
    json: bool,
    full: bool,
    tags: &[String],
    leader: Option<&str>,
) -> Result<()> {
    let report = engine.reconcile()?;
    if report.pruned > 0 {
        eprintln!(
            "{} pruned {} ghost workspace record(s) with missing directories",
            "!".yellow(),
            report.pruned
        );
    }

    let workspaces = engine.list()?;
    let last_merge = last_project_merge(&engine)?;
    // The rest only reads files, and an open database would lock out other commands.
    let _reading = engine.reading_lock()?;
    drop(engine);
    if json {
        let rows: Vec<_> = shown_workspaces(&workspaces)
            .into_iter()
            .filter(|w| selected(w, tags, leader))
            .collect::<Vec<_>>()
            .par_iter()
            .map(|ws| {
                let mut row = json!({
                    "name": ws.name,
                    "status": status_of(ws),
                    "changed_files": changed_files(ws),
                    "path": ws.path,
                    "parent": workspaces.iter().find(|w| Some(w.id) == ws.parent_id).map(|w| &w.name),
                    "created_at": ws.created_at,
                    "owner": ws.owner,
                    "description": ws.description,
                    "state": ws.state.map(TaskState::as_str),
                    "summary": ws.summary,
                    "state_at": ws.state_at,
                    "approvals": ws.approvals,
                    "reviews": ws.reviews_needed(),
                    "behind": behind(ws, last_merge),
                    "leader": ws.leader,
                    "tags": ws.tags,
                });
                if full {
                    row["brief"] = json!(ws.brief);
                    row["notes"] = json!(ws.notes);
                }
                row
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if workspaces.is_empty() {
        println!("No workspaces. Create one with `shadow new <name>`.");
        return Ok(());
    }

    let all_shown = shown_workspaces(&workspaces);
    let hidden = workspaces.len() - all_shown.len();
    let shown: Vec<&Workspace> = all_shown
        .into_iter()
        .filter(|w| selected(w, tags, leader))
        .collect();
    // Counting reads every workspace, so do it in parallel.
    let counts: Vec<Option<usize>> = shown.par_iter().map(|ws| changed_files(ws)).collect();

    println!(
        "{:<16} {:<12} {:<10} {:<10} {}",
        "NAME".bold(),
        "STATUS".bold(),
        "AGE".bold(),
        "DELTA".bold(),
        "LINEAGE".bold()
    );
    for (ws, count) in shown.into_iter().zip(counts) {
        // A task is shown by its state; active or idle says nothing about its progress.
        let status = match ws.state {
            Some(state) if ws.status != WorkspaceStatus::Merged => state.as_str(),
            _ => status_of(ws),
        };
        let status = match status {
            "merged" => "merged".blue(),
            "active" => "active".green(),
            other => other.yellow(),
        };
        let status = if behind(ws, last_merge) {
            format!("{status} behind").yellow()
        } else {
            status
        };
        let delta = match count {
            Some(n) => format!("{n} files"),
            None if gone(ws) => "-".to_string(),
            None => "unreadable".to_string(),
        };
        let owner = ws
            .owner
            .as_deref()
            .map(|o| format!(" [owner: {}]", shorten(o, 30)))
            .unwrap_or_default();
        println!(
            "{:<16} {:<12} {:<10} {:<10} {}",
            format!("{}{owner}", ws.name),
            status,
            humanize_age(ws.created_at),
            delta,
            describe_lineage(&workspaces, ws)
        );
        // On their own line, so that the columns above stay aligned.
        let about: Vec<String> = ws
            .description
            .as_deref()
            .map(|d| shorten(d, 60))
            .into_iter()
            .chain(
                [state_note(ws), lead_note(ws)]
                    .into_iter()
                    .map(|s| s.trim().to_string()),
            )
            .filter(|s| !s.is_empty())
            .collect();
        if !about.is_empty() {
            println!("  {}", about.join(" "));
        }
    }
    if hidden > 0 {
        println!("{hidden} older merged workspaces not shown");
    }
    Ok(())
}

pub(super) fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max - 3).collect();
    format!("{head}...")
}

fn status_of(ws: &Workspace) -> &'static str {
    match ws.status {
        WorkspaceStatus::Merged => "merged",
        _ if Heartbeat::new(Path::new(&ws.path)).is_alive() => "active",
        _ => "idle",
    }
}

/// Merged, or its folder was removed since the database was read.
fn gone(ws: &Workspace) -> bool {
    ws.status == WorkspaceStatus::Merged || !Path::new(&ws.path).exists()
}

/// `None` when the workspace is merged or cannot be read.
fn changed_files(ws: &Workspace) -> Option<usize> {
    if gone(ws) {
        return None;
    }
    Some(workspace_changes_quick(Path::new(&ws.path)).ok()?.len())
}

fn cmd_diff(engine: Engine, name: &str, json: bool, path: Option<&str>) -> Result<()> {
    let ws = engine.find(name)?;
    // Only files are read from here on, so release the database for other commands.
    let _reading = engine.reading_lock()?;
    drop(engine);
    let ws_path = Path::new(&ws.path);

    let mut changes = workspace_changes(ws_path)?;
    changes.retain(|c| path.is_none_or(|p| c.path.starts_with(p)));
    if json {
        let rows: Vec<_> = changes
            .iter()
            .map(|c| json!({"path": c.path, "change": format!("{:?}", c.kind).to_lowercase()}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if changes.is_empty() {
        println!("No changes in '{}' relative to base.", name);
        return Ok(());
    }

    let base_dir = ws_path.join(BASELINE_DIR);
    for change in &changes {
        let (label, marker) = match change.kind {
            ChangeKind::Added => ("added", "+".green()),
            ChangeKind::Modified => ("modified", "~".yellow()),
            ChangeKind::Deleted => ("deleted", "-".red()),
        };
        println!("{} {} ({label})", marker, change.path.bold());

        if change.kind != ChangeKind::Modified {
            continue;
        }
        let read = |dir: &Path| {
            Blob::read(dir, &change.path)?
                .with_context(|| format!("'{}' is missing in {}", change.path, dir.display()))
        };
        let (old, new) = (read(&base_dir)?, read(ws_path)?);
        if old.kind != new.kind {
            println!("  {:?} -> {:?}", old.kind, new.kind);
        }
        match (as_text(&old.bytes), as_text(&new.bytes)) {
            (Some(old), Some(new)) => print_line_diff(old, new),
            _ if old.bytes != new.bytes => println!("  binary content differs"),
            _ => {}
        }
    }
    Ok(())
}

fn cmd_exec(
    engine: Engine,
    name: &str,
    timeout: Option<std::time::Duration>,
    json: bool,
    exit_with: Option<u32>,
    cmd: Vec<String>,
) -> Result<()> {
    if cmd.is_empty() {
        anyhow::bail!("no command specified; usage: shadow exec <name> -- <cmd...>");
    }
    let ws = engine.find(name).and_then(|ws| engine.for_caller(ws))?;
    check_unfrozen(&ws)?;
    if !json {
        eprintln!("running in {} ({})", ws.name, ws.path);
    }
    let ws_path = Path::new(&ws.path);
    let root = engine.root().to_path_buf();
    // The open database locks out every other shadow process, so release it
    // before running a command of unknown length.
    let _busy = engine.hold(&ws)?;
    drop(engine);

    // Local artifact isolation: keep build output inside the workspace. npm's
    // download cache is safe to share, and saves downloading everything again.
    let artifacts = ws_path.join(".shadow-artifacts");
    std::fs::create_dir_all(&artifacts)?;

    let target = artifacts.join("target");
    if Path::new(&cmd[0]).file_stem() == Some("cargo".as_ref()) {
        match reuse_dependencies(&root, ws_path, &target, &cmd[1..]) {
            Ok(true) => eprintln!("reusing the dependencies compiled in the project"),
            Ok(false) => {}
            Err(e) => eprintln!(
                "{} could not reuse the project's compiled dependencies: {e:#}",
                "!".yellow()
            ),
        }
    }

    let program = if cfg!(windows) {
        find_program(&cmd[0], ws_path)
    } else {
        None
    };
    let mut command = std::process::Command::new(program.unwrap_or_else(|| (&cmd[0]).into()));
    command.args(&cmd[1..]);
    command.current_dir(ws_path);
    command.env("CARGO_TARGET_DIR", target);
    command.env("NODE_PATH", ws_path.join("node_modules"));
    command.env("SHADOW_WORKSPACE", &ws.name);
    command.env("SHADOW_WORKSPACE_PATH", ws_path);

    // Refresh the heartbeat for the entire command runtime, however long it
    // runs, so the workspace never looks idle mid-build.
    let _guard = Heartbeat::new(ws_path).start_refresher();

    ignore_ctrl_c();
    let (status, stdout, stderr) = run_command(
        &mut command,
        timeout,
        &cmd[0],
        json.then_some(20_000),
        exit_with,
    )
    .with_context(|| format!("failed to spawn '{}'", cmd[0]))?;
    // A timeout is 124, as with timeout(1); a stopped process has no status.
    let code = status.map_or(124, |s| s.code().unwrap_or(1));
    if json {
        println!(
            "{}",
            json!({"exit_code": code, "stdout": stdout.text, "stderr": stderr.text, "timed_out": status.is_none(), "truncated": stdout.truncated || stderr.truncated})
        );
    }
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// The last characters a child wrote, and whether earlier ones were cut.
#[derive(Default)]
pub(crate) struct Captured {
    pub text: String,
    pub truncated: bool,
}

/// A private temporary file that a child writes its output to. A file, not a
/// pipe: a background process the command started cannot keep us waiting.
fn spool() -> std::io::Result<(std::fs::File, std::path::PathBuf)> {
    let path = std::env::temp_dir().join(format!("shadow-out-{}", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    Ok((options.open(&path)?, path))
}

/// Windows hands every inheritable handle to a child, our own stdout pipe too: a
/// background process the command starts would keep whoever reads us waiting.
fn keep_own_handles() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle has no preconditions; a null or invalid handle
            // only makes SetHandleInformation fail, which is fine here.
            unsafe {
                SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// The last `keep` characters of a spooled output, and whether earlier ones were cut.
fn tail_of(path: &std::path::Path, keep: usize) -> Captured {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    let mut start = 0;
    if let Ok(mut file) = std::fs::File::open(path) {
        let len = file.metadata().map_or(0, |m| m.len());
        start = len.saturating_sub(4 * keep as u64 + 4); // a character is at most four bytes
        let _ = file.seek(SeekFrom::Start(start));
        let _ = file.take(len - start).read_to_end(&mut bytes);
    }
    let _ = std::fs::remove_file(path);
    let skip = if start > 0 {
        bytes.iter().take_while(|b| *b & 0xC0 == 0x80).count()
    } else {
        0
    };
    let text = String::from_utf8_lossy(&bytes[skip..]);
    let count = text.chars().count();
    Captured {
        text: text.chars().skip(count.saturating_sub(keep)).collect(),
        truncated: start > 0 || count > keep,
    }
}

/// Run `command` and wait for it. Past `limit`, its whole process tree is stopped and the
/// status is `None`. With `keep`, the last characters of its stdout and stderr are returned
/// instead of shown.
pub(crate) fn run_command(
    command: &mut std::process::Command,
    limit: Option<std::time::Duration>,
    program: &str,
    keep: Option<usize>,
    watch: Option<u32>,
) -> std::io::Result<(Option<std::process::ExitStatus>, Captured, Captured)> {
    if limit.is_none() && keep.is_none() && watch.is_none() {
        return Ok((
            Some(command.status()?),
            Captured::default(),
            Captured::default(),
        ));
    }
    // Its own group lets the kill reach its children, but takes it out of reach of
    // Ctrl-C, so only when nobody is at the terminal.
    // shortcut: at a terminal only the command itself is stopped, not what it started.
    let group =
        cfg!(unix) && (limit.is_some() || watch.is_some()) && !std::io::stdin().is_terminal();
    #[cfg(unix)]
    if group {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let spools = match keep {
        Some(_) => {
            let ((out, out_path), (err, err_path)) = (spool()?, spool()?);
            command
                .stdin(std::process::Stdio::null())
                .stdout(out)
                .stderr(err);
            keep_own_handles();
            Some((out_path, err_path))
        }
        None => None,
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            // The program did not start, so nothing else will remove the spool files.
            for path in spools.iter().flat_map(|(out, err)| [out, err]) {
                let _ = std::fs::remove_file(path);
            }
            return Err(e);
        }
    };
    let mut status = None;
    if limit.is_some() || watch.is_some() {
        let start = std::time::Instant::now();
        let mut ticks = 0u32;
        loop {
            if let Some(s) = child.try_wait()? {
                status = Some(s);
                break;
            }
            // Checked once a second: on unix each check starts a process.
            ticks += 1;
            let gone = watch.is_some_and(|pid| ticks.is_multiple_of(10) && !alive(pid));
            if gone || limit.is_some_and(|l| start.elapsed() >= l) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    } else {
        status = Some(child.wait()?);
    }
    if status.is_none() {
        kill_tree(child.id(), group);
        child.wait()?;
        if let Some(limit) = limit {
            eprintln!(
                "'{program}' did not finish within {}s and was stopped",
                limit.as_secs()
            );
        }
    }
    let (out, err) = match (spools, keep) {
        (Some((o, e)), Some(keep)) => (tail_of(&o, keep), tail_of(&e, keep)),
        _ => Default::default(),
    };
    Ok((status, out, err))
}

fn cmd_commit(
    engine: &Engine,
    ws: &Workspace,
    agent: Option<&str>,
    message: &str,
    json: bool,
) -> Result<()> {
    let commit = engine.commit_as(ws, agent, message)?;
    if json {
        println!("{}", json!({"id": commit.id, "message": message}));
        return Ok(());
    }
    println!(
        "{} checkpoint {} {}",
        "✓".green(),
        &commit.id.to_string()[..8],
        message
    );
    Ok(())
}

fn cmd_log(engine: &Engine, json: bool, ops: bool) -> Result<()> {
    if ops {
        return cmd_ops(engine, json);
    }
    let commits = engine.commits()?;
    let workspaces = engine.list()?;
    let owner = |c: &Commit| {
        let ws = workspaces.iter().find(|w| w.id == c.workspace_id);
        ws.map(|w| w.name.as_str())
    };
    if json {
        let rows: Vec<_> = commits
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "workspace": owner(c),
                    "message": c.message,
                    "timestamp": c.timestamp,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if commits.is_empty() {
        println!("No checkpoints yet. Use `shadow commit -m \"...\"`.");
        return Ok(());
    }
    for c in commits {
        println!(
            "{} {} {}: {}",
            c.timestamp.format("%Y-%m-%d %H:%M:%S"),
            c.id.to_string()[..8].yellow(),
            owner(&c).unwrap_or("(removed)"),
            c.message
        );
    }
    Ok(())
}

fn cmd_restore(engine: &Engine, checkpoint: &str, json: bool) -> Result<()> {
    let commit = engine.restore(checkpoint)?;
    if json {
        println!("{}", json!({"id": commit.id, "message": commit.message}));
        return Ok(());
    }
    println!(
        "{} restored checkpoint {} {}",
        "✓".green(),
        &commit.id.to_string()[..8],
        commit.message
    );
    Ok(())
}

fn cmd_conflicts(engine: &Engine, name: Option<&str>, json: bool) -> Result<()> {
    let rows = crate::merger::conflicts::pending(engine, name)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No conflicts pending.");
    }
    for r in rows {
        let state = if r.resolved {
            "resolved".green()
        } else {
            "unresolved".yellow()
        };
        println!(
            "{} {} ({state}) staged: {}",
            r.merge,
            r.path.bold(),
            r.staged_path
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // one flag per merge option; a struct would only rename them
fn cmd_merge(
    engine: &Engine,
    workspaces: &[String],
    out: Option<&str>,
    dry_run: bool,
    force: bool,
    abort: bool,
    approved: bool,
    resume: bool,
    check: Option<&str>,
    check_timeout: Duration,
    json: bool,
    agent: Option<&str>,
    chief: bool,
) -> Result<()> {
    anyhow::ensure!(
        check.is_none() || out.is_none(),
        "--check works with merges into the project, not with --out"
    );
    anyhow::ensure!(
        !(dry_run && check.is_some()),
        "--check does not run in a dry run"
    );
    if resume {
        let queue = load_queue(engine)?.context("no merge to continue")?;
        check_leads(engine, &queue.remaining, agent, chief)?;
        return run_queue(engine, queue, json, agent, chief);
    }
    let queued = approved || (workspaces.len() > 1 && out.is_none());
    if abort && queued {
        return match load_queue(engine)? {
            Some(queue) => {
                check_leads(engine, &queue.remaining, agent, chief)?;
                abort_queue(engine, queue, json)
            }
            None => {
                anyhow::bail!("nothing to abort: no merge of several workspaces is in progress")
            }
        };
    }
    if abort
        && workspaces.is_empty()
        && let Some(queue) = load_queue(engine)?
    {
        return abort_queue(engine, queue, json);
    }
    // A single merge may run beside a running queue: it takes the merge turn like any merge.
    if !dry_run && queue_path(engine).exists() && (queued || !queue_running(engine)?) {
        anyhow::bail!(
            "a merge of several workspaces is in progress; --continue or --abort it first"
        );
    }
    if queued {
        anyhow::ensure!(
            out.is_none(),
            "several workspaces merge one after another; --out is for two"
        );
        let names = match approved {
            true => {
                anyhow::ensure!(workspaces.is_empty(), "--approved takes no workspace names");
                approved_queue(engine, agent, chief)?
            }
            false => workspaces.to_vec(),
        };
        if names.is_empty() {
            if json {
                println!(
                    "{}",
                    json!({"merged": [], "sent_back": [], "conflict": null, "remaining": []})
                );
            } else {
                println!("nothing approved to merge");
            }
            return Ok(());
        }
        for (i, name) in names.iter().enumerate() {
            anyhow::ensure!(!names[..i].contains(name), "'{name}' is listed twice");
        }
        if dry_run {
            return preview_queue(engine, &names, json);
        }
        check_merge_names(engine, &names, force, agent, chief)?;
        let queue = Queue {
            remaining: names,
            force,
            merged: Vec::new(),
            check: check.map(str::to_string),
            check_timeout: check_timeout.as_secs(),
        };
        create_queue(engine, &queue)?;
        return run_queue(engine, queue, json, agent, chief);
    }
    if abort {
        let key = match (workspaces, out) {
            ([one], None) => one.clone(),
            ([a, b], Some(_)) => format!("{a}+{b}"),
            _ => anyhow::bail!(
                "usage: shadow merge <ws> --abort | shadow merge <ws1> <ws2> --out <new> --abort"
            ),
        };
        check_leads(engine, workspaces, agent, chief)?;
        let aborted = crate::merger::conflicts::abort(engine, &key)?;
        // A revert copy with conflicts is only for settling them: drop it with them.
        let dropped = key.starts_with("revert-") && engine.find(&key).is_ok();
        if dropped {
            engine.drop(&key)?;
        }
        if json {
            println!(
                "{}",
                json!({"merge": key, "aborted": aborted, "dropped": dropped})
            );
        } else if aborted {
            let copy = if dropped { " and dropped its copy" } else { "" };
            println!(
                "{} aborted the merge of '{key}'{copy}; nothing was changed",
                "✓".green()
            );
        } else {
            println!("No conflicts pending for '{key}'.");
        }
        return Ok(());
    }
    if !dry_run {
        check_merge_names(engine, workspaces, force, agent, chief)?;
    }
    let report = match (workspaces.len(), out) {
        (1, None) => {
            let check = check.map(|command| conflicts::Check {
                command,
                timeout: check_timeout,
            });
            conflicts::promote_checked(engine, &workspaces[0], dry_run, check.as_ref(), &|| {
                check_merge_names(engine, workspaces, force, agent, chief)
            })
            .map_err(|e| again(e, "merge"))?
        }
        (2, Some(out)) => {
            warn_if_large(engine);
            crate::merger::conflicts::integrate(
                engine,
                &workspaces[0],
                &workspaces[1],
                out,
                dry_run,
            )?
        }
        (1, Some(_)) => anyhow::bail!("--out requires two source workspaces"),
        (2, None) => anyhow::bail!("integration merge requires --out <new-workspace>"),
        _ => anyhow::bail!("usage: shadow merge <ws> | shadow merge <ws1> <ws2> --out <new>"),
    };
    if let Some(result) = report.check.as_ref().filter(|c| !c.passed) {
        let note = check_note(result);
        let ws = engine.find(&workspaces[0])?;
        if matches!(ws.state, Some(TaskState::Review | TaskState::Approved)) {
            engine.demote(&ws, None, &note)?;
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
            std::process::exit(1);
        }
        print_check_output(result);
        anyhow::bail!("{note}; nothing was merged");
    }
    if !dry_run && report.clean && out.is_none() {
        engine.note_merged(&workspaces[0], agent, "merged into the project")?;
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        // The report already says what conflicted; a second error object would not be one value.
        if !report.clean {
            std::process::exit(1);
        }
    }
    let verb = report.kind.as_str();
    if dry_run {
        if !json {
            if report.clean {
                println!(
                    "would apply {} file(s), {} deletion(s)",
                    report.written.len(),
                    report.deleted.len(),
                );
                for p in &report.written {
                    println!("  + {p}");
                }
                for p in &report.deleted {
                    println!("  - {p}");
                }
            } else {
                for c in &report.conflicts {
                    println!("  ! {} would conflict", c.path);
                }
            }
            println!("nothing was changed");
        }
        if report.clean {
            return Ok(());
        }
        anyhow::bail!(
            "{verb} would conflict in {} file(s)",
            report.conflicts.len()
        );
    }
    if report.clean {
        if json {
            return Ok(());
        }
        let dest = report
            .output_workspace
            .as_deref()
            .map(|w| format!(" into new workspace '{w}'"))
            .unwrap_or_else(|| " into the project root".to_string());
        println!(
            "{} {verb}: applied {} file(s), {} deletion(s){dest}",
            "✓".green(),
            report.written.len(),
            report.deleted.len(),
        );
        return Ok(());
    }

    let headless =
        json || env::var_os("SHADOW_HEADLESS").is_some() || !std::io::stdout().is_terminal();
    if headless {
        if let Some(json) = &report.conflicts_json {
            eprintln!("  conflicts manifest: {}", json.display());
        }
    } else {
        for c in &report.conflicts {
            eprintln!("  {} {}", "!".yellow(), c.path.bold());
            for h in &c.hunks {
                eprintln!(
                    "      conflict at ours lines {}-{} vs theirs lines {}-{}",
                    h.ours_start, h.ours_end, h.theirs_start, h.theirs_end
                );
            }
            eprintln!("      staged with markers: {}", c.staged_path.display());
            if let Some(cmd) = editor_suggestion(c) {
                eprintln!("      resolve with: {cmd}");
            }
        }
        if let Some(json) = &report.conflicts_json {
            eprintln!("  conflicts manifest: {}", json.display());
        }
    }
    // An error, so that scripts and agents see a non-zero exit status.
    anyhow::bail!(
        "{verb} aborted: {} conflicted file(s); target left untouched",
        report.conflicts.len()
    )
}

/// Build an editor invocation that jumps to the first conflicted hunk.
fn editor_suggestion(conflict: &crate::merger::conflicts::FileConflict) -> Option<String> {
    let editor = env::var("SHADOW_EDITOR")
        .or_else(|_| env::var("EDITOR"))
        .ok()?;
    let text = std::fs::read_to_string(&conflict.staged_path).unwrap_or_default();
    let line = first_marker_line(&text);
    let path = conflict.staged_path.display().to_string();
    if editor.contains("code") || editor.contains("cursor") {
        Some(format!("{editor} --goto {path}:{line}"))
    } else {
        Some(format!("{editor} {path}"))
    }
}

/// The 1-based line of the first conflict marker in `text`, or 1.
fn first_marker_line(text: &str) -> usize {
    text.lines()
        .position(|l| l.starts_with("<<<<<<< "))
        .map_or(1, |i| i + 1)
}

#[cfg(test)]
mod editor_tests {
    use super::first_marker_line;

    #[test]
    fn editor_jumps_to_the_first_marker_in_the_staged_file() {
        assert_eq!(first_marker_line("a\nb\n<<<<<<< ws\nx\n"), 3);
        assert_eq!(first_marker_line("no markers\n"), 1);
    }
}

fn cmd_sync(
    engine: &Engine,
    name: Option<&str>,
    clean_only: bool,
    all: bool,
    json: bool,
    agent: Option<&str>,
    chief: bool,
) -> Result<()> {
    if all {
        return cmd_sync_all(engine, json, agent, chief);
    }
    let name = name.context("sync needs a workspace name, or --all")?;
    let ws = engine.find(name)?;
    check_lead_or_owner(&ws, agent, chief)?;
    if clean_only {
        return cmd_sync_clean(engine, name, json);
    }
    let report = crate::merger::conflicts::sync(engine, name)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "{} synced {} file(s) from the project, {} conflict(s)",
            match report.conflicts.is_empty() {
                true => "✓".green(),
                false => "!".yellow(),
            },
            report.updated.len(),
            report.conflicts.len()
        );
        for path in &report.conflicts {
            println!("  {} {}", "!".yellow(), path.bold());
        }
    }
    if report.conflicts.is_empty() {
        return Ok(());
    }
    if json {
        std::process::exit(1);
    }
    let next = match ws.state {
        Some(_) => format!(
            "resolve them (`shadow resolve {name} <file> --take edited|workspace|project`), then promote"
        ),
        None => "resolve them, then merge".to_string(),
    };
    anyhow::bail!(
        "sync left {} conflicted file(s); {next}",
        report.conflicts.len()
    )
}

/// Name the command to repeat after a check stopped a merge or a revert.
fn again(e: anyhow::Error, what: &str) -> anyhow::Error {
    match e.is::<conflicts::CheckStopped>() {
        true => anyhow::anyhow!("{e:#}; run the {what} again"),
        false => e,
    }
}

/// The arguments of `revert`.
struct RevertArgs<'a> {
    name: Option<&'a str>,
    op: Option<&'a str>,
    sync: bool,
    check: Option<&'a str>,
    timeout: Option<Duration>,
    json: bool,
}

fn cmd_revert(engine: &Engine, args: &RevertArgs) -> Result<()> {
    let check = args.check.map(|command| conflicts::Check {
        command,
        timeout: args.timeout.unwrap_or(Duration::from_secs(600)),
    });
    let report = match (args.op, args.sync, args.name) {
        (Some(op), _, _) => {
            conflicts::revert_op(engine, op, check.as_ref()).map_err(|e| again(e, "revert"))?
        }
        (None, true, Some(name)) => conflicts::revert_sync(engine, name)?,
        (None, false, Some(name)) => {
            conflicts::revert(engine, name, check.as_ref()).map_err(|e| again(e, "revert"))?
        }
        (None, _, None) => anyhow::bail!("name a workspace, or give --op <id>"),
    };
    if let Some(copy) = report
        .conflict_workspace
        .as_deref()
        .filter(|_| !report.clean)
    {
        let files: Vec<&str> = report.conflicts.iter().map(|c| c.path.as_str()).collect();
        if args.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
            std::process::exit(1);
        }
        anyhow::bail!(
            "the revert conflicts with the project in {}; nothing was reverted. Resolve them with \
             `shadow conflicts {copy}` and `shadow resolve {copy} <path> --take ...`, then \
             `shadow merge {copy}` (or `shadow merge {copy} --abort`, which also drops the copy)",
            files.join(", ")
        );
    }
    if let Some(result) = report.check.as_ref().filter(|c| !c.passed) {
        anyhow::bail!(
            "check `{}` failed with exit {}; nothing was reverted",
            result.command,
            result.exit_code
        );
    }
    anyhow::ensure!(
        report.clean,
        "the revert conflicts with the project; nothing was reverted"
    );
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let what = args.name.or(args.op).unwrap_or_default();
    println!(
        "{} reverted '{what}': {} file(s) back, {} removed",
        "✓".green(),
        report.written.len(),
        report.deleted.len()
    );
    Ok(())
}

/// The operations, newest first: id, time, kind and what they did (`log --ops`).
fn cmd_ops(engine: &Engine, json: bool) -> Result<()> {
    let mut ops = engine.db().operations()?;
    ops.reverse();
    if json {
        let rows: Vec<_> = ops
            .iter()
            .map(|op| json!({"id": op.id, "operation": op.operation, "timestamp": op.timestamp, "details": op.details}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for op in &ops {
        println!(
            "{} {} {:<18} {}",
            op.id,
            op.timestamp.format("%Y-%m-%d %H:%M:%SZ"),
            op.operation,
            op.details.as_deref().unwrap_or_default()
        );
    }
    Ok(())
}

fn cmd_sync_clean(engine: &Engine, name: &str, json: bool) -> Result<()> {
    match conflicts::sync_clean(engine, name)? {
        CleanSync::Updated(files) => {
            if json {
                println!("{}", json!({"synced": files, "needs_sync": []}));
            } else {
                println!("{} synced '{name}': {} file(s)", "✓".green(), files.len());
                for file in &files {
                    println!("  {file}");
                }
            }
            Ok(())
        }
        CleanSync::Conflicts(paths) => {
            if json {
                println!("{}", json!({"synced": [], "needs_sync": paths}));
                std::process::exit(1);
            }
            anyhow::bail!(
                "'{name}' conflicts with the project in {}; nothing changed",
                paths.join(", ")
            )
        }
    }
}

/// Clean-sync every idle active task; the ones that cannot sync cleanly are reported, not touched.
fn cmd_sync_all(engine: &Engine, json: bool, agent: Option<&str>, chief: bool) -> Result<()> {
    let mut synced: Vec<(String, Vec<String>)> = Vec::new();
    let mut needs_sync: Vec<(String, Vec<String>)> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for ws in engine.list()? {
        if ws.status != WorkspaceStatus::Active || ws.review_of.is_some() {
            continue;
        }
        // Stacked, frozen and busy tasks are refused by sync_clean, which reports them as skipped.
        if let Err(e) = check_lead(&ws, agent, chief) {
            skipped.push((ws.name, e.to_string()));
            continue;
        }
        match conflicts::sync_clean(engine, &ws.name) {
            Ok(CleanSync::Updated(files)) if files.is_empty() => {}
            Ok(CleanSync::Updated(files)) => synced.push((ws.name, files)),
            Ok(CleanSync::Conflicts(paths)) => needs_sync.push((ws.name, paths)),
            Err(e) => skipped.push((ws.name, e.to_string())),
        }
    }
    if json {
        println!(
            "{}",
            json!({
                "synced": synced.iter().map(|(w, f)| json!({"workspace": w, "files": f})).collect::<Vec<_>>(),
                "needs_sync": needs_sync.iter().map(|(w, c)| json!({"workspace": w, "conflicts": c})).collect::<Vec<_>>(),
                "skipped": skipped.iter().map(|(w, r)| json!({"workspace": w, "reason": r})).collect::<Vec<_>>(),
            })
        );
        return Ok(());
    }
    for (name, files) in &synced {
        println!("updated: {name} ({} files)", files.len());
    }
    for (name, paths) in &needs_sync {
        println!(
            "needs sync (conflicts, left as it was): {name}: {}",
            paths.join(", ")
        );
    }
    for (name, reason) in &skipped {
        println!("skipped: {name}: {reason}");
    }
    Ok(())
}

fn cmd_drop(engine: &Engine, name: &str, json: bool) -> Result<()> {
    engine.drop(name)?;
    if json {
        println!("{}", json!({"name": name}));
    } else {
        println!("{} dropped '{}'", "✓".green(), name);
    }
    Ok(())
}

fn cmd_undo(engine: &Engine, json: bool) -> Result<()> {
    let op = engine.undo()?;
    if json {
        println!(
            "{}",
            json!({"operation": op.operation, "details": op.details})
        );
        return Ok(());
    }
    println!(
        "{} undid: {}",
        "↶".yellow(),
        op.details.unwrap_or(op.operation)
    );
    Ok(())
}

/// Render a workspace's ancestry as `main -> parent -> ... -> name`.
///
/// Takes the pre-loaded workspace list so callers looping over many workspaces
/// don't trigger a full metadata scan per row.
fn describe_lineage(all: &[Workspace], ws: &Workspace) -> String {
    let mut chain = vec![ws.name.clone()];
    let mut cursor = ws.parent_id;
    while let Some(pid) = cursor {
        match all.iter().find(|w| w.id == pid) {
            Some(parent) => {
                chain.push(parent.name.clone());
                cursor = parent.parent_id;
            }
            None => break,
        }
    }
    chain.push("main".to_string());
    chain.reverse();
    chain.join(" -> ")
}

/// Warn (non-blocking) when the project tree is large enough that cloning it
/// into a workspace deserves a heads-up.
///
/// Uses the exact copy set (`tree_stats` skips everything `materialize`
/// skips), so the numbers describe the real clone cost. Runs on stderr and
/// never prompts: script/agent flows stay unattended.
fn warn_if_large(engine: &Engine) {
    let Ok((bytes, files)) = crate::co_w::cow::tree_stats(engine.root()) else {
        return;
    };
    if bytes > WARN_TREE_BYTES || files > WARN_TREE_FILES {
        let cost = if crate::co_w::fs_utils::is_problematic_fs(engine.fs_name()) {
            "full copies plus a pristine baseline copy per workspace"
        } else {
            "cheap CoW reflinks (only edited files cost space)"
        };
        eprintln!(
            "{} large project tree: {} across {files} files — each workspace clones all \
             of it ({cost}); .git, dependencies, caches and build output are excluded",
            "!".yellow(),
            humanize_bytes(bytes),
        );
    }
}

fn humanize_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn humanize_age(created: chrono::DateTime<chrono::Utc>) -> String {
    let secs = (chrono::Utc::now() - created).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Print a colorized, git-style line diff with 3 lines of context.
///
/// Unchanged runs longer than the context window collapse into a `...`
/// marker instead of flooding the terminal.
fn print_line_diff(old: &str, new: &str) {
    const CONTEXT: usize = 3;
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let ops = compare(&old, &new);
    for (i, op) in ops.iter().enumerate() {
        let (left, right) = (&old[op.old_range()], &new[op.new_range()]);
        if op.tag() != DiffTag::Equal {
            left.iter()
                .for_each(|l| println!("{}", format!("- {l}").red()));
            right
                .iter()
                .for_each(|r| println!("{}", format!("+ {r}").green()));
            continue;
        }
        // Context after the change before and before the change after.
        let head = if i == 0 { 0 } else { CONTEXT.min(left.len()) };
        let last = i + 1 == ops.len();
        let tail = if last {
            0
        } else {
            CONTEXT.min(left.len() - head)
        };
        left[..head].iter().for_each(|l| println!("  {l}"));
        if !last && i > 0 && head + tail < left.len() {
            println!("  {}", "...".dimmed());
        }
        left[left.len() - tail..]
            .iter()
            .for_each(|l| println!("  {l}"));
    }
}

#[cfg(test)]
mod tests {
    use super::humanize_bytes;

    #[test]
    fn humanize_bytes_scales() {
        assert_eq!(humanize_bytes(0), "0 B");
        assert_eq!(humanize_bytes(1023), "1023 B");
        assert_eq!(humanize_bytes(1024), "1.0 KiB");
        assert_eq!(humanize_bytes(1536), "1.5 KiB");
        assert_eq!(humanize_bytes(3 * 1024 * 1024), "3.0 MiB");
        assert_eq!(humanize_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
    }
}
