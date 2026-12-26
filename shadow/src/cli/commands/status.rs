// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! `status`: the workspaces and how far each one is.

use super::*;
use crate::storage::models::Note;

/// How many merged workspaces `status` lists.
const MERGED_SHOWN: usize = 5;

/// The workspaces `status` lists: of the merged ones only the newest `MERGED_SHOWN`.
fn shown_workspaces(oldest_first: &[Workspace]) -> Vec<&Workspace> {
    let mut merged = 0;
    let mut shown: Vec<_> = oldest_first
        .iter()
        .rev()
        .filter(|ws| {
            merged += (ws.status == WorkspaceStatus::Merged) as usize;
            ws.status != WorkspaceStatus::Merged || merged <= MERGED_SHOWN
        })
        .collect();
    shown.reverse();
    shown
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

/// Whether a task has all of `tags` and, when given, is led by `leader`.
pub(super) fn selected(ws: &Workspace, tags: &[String], leader: Option<&str>) -> bool {
    tags.iter().all(|t| ws.tags.contains(t)) && leader.is_none_or(|l| same(ws.leader.as_deref(), l))
}

/// A workspace in the answer of `status`.
#[derive(serde::Serialize)]
struct Row<'a> {
    name: &'a str,
    status: &'static str,
    changed_files: Option<usize>,
    path: &'a str,
    parent: Option<&'a str>,
    created_at: DateTime<Utc>,
    owner: Option<&'a str>,
    description: Option<&'a str>,
    state: Option<TaskState>,
    summary: Option<&'a str>,
    state_at: Option<DateTime<Utc>>,
    approvals: &'a [String],
    reviews: u32,
    behind: bool,
    leader: Option<&'a str>,
    tags: &'a [String],
    #[serde(flatten)]
    full: Option<Full<'a>>,
}

/// What `status --full` adds.
#[derive(serde::Serialize)]
struct Full<'a> {
    brief: Option<&'a str>,
    notes: &'a [Note],
}

fn status_row<'a>(
    workspaces: &'a [Workspace],
    ws: &'a Workspace,
    changed: Option<usize>,
    behind: bool,
    full: bool,
) -> Row<'a> {
    let parent = workspaces.iter().find(|w| Some(w.id) == ws.parent_id);
    Row {
        name: &ws.name,
        status: status_of(ws),
        changed_files: changed,
        path: &ws.path,
        parent: parent.map(|w| w.name.as_str()),
        created_at: ws.created_at,
        owner: ws.owner.as_deref(),
        description: ws.description.as_deref(),
        state: ws.state,
        summary: ws.summary.as_deref(),
        state_at: ws.state_at,
        approvals: &ws.approvals,
        reviews: ws.reviews_needed(),
        behind,
        leader: ws.leader.as_deref(),
        tags: &ws.tags,
        full: full.then_some(Full {
            brief: ws.brief.as_deref(),
            notes: &ws.notes,
        }),
    }
}

fn status_line(
    workspaces: &[Workspace],
    ws: &Workspace,
    changed: Option<usize>,
    behind: bool,
) -> String {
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
    let status = if behind {
        format!("{status} behind").yellow()
    } else {
        status
    };
    let delta = match changed {
        Some(n) => format!("{n} files"),
        None if gone(ws) => "-".to_string(),
        None => "unreadable".to_string(),
    };
    let owner = ws
        .owner
        .as_deref()
        .map(|o| format!(" [owner: {}]", shorten(o, 30)))
        .unwrap_or_default();
    let line = format!(
        "{:<16} {:<12} {:<10} {:<10} {}",
        format!("{}{owner}", ws.name),
        status,
        humanize_age(ws.created_at),
        delta,
        describe_lineage(workspaces, ws)
    );
    // On their own line, so that the columns above stay aligned.
    let about = about(ws);
    match about.is_empty() {
        true => line,
        false => format!("{line}\n  {}", about.join(" ")),
    }
}

/// What a workspace is for, how far its task is, and who leads it.
fn about(ws: &Workspace) -> Vec<String> {
    let mut about = Vec::new();
    about.extend(ws.description.as_ref().map(|d| shorten(d, 60)));
    if let Some(state) = ws.state {
        let mut note = state.as_str().to_string();
        if ws.in_review() {
            note += &format!(" approvals {}/{}", ws.approvals.len(), ws.reviews_needed());
        }
        if let Some(at) = ws.state_at {
            note += &format!(" {}", humanize_age(at));
        }
        if let Some(summary) = &ws.summary {
            note += &format!(": {}", shorten(summary, 60));
        }
        about.push(note);
    }
    about.extend(ws.leader.as_ref().map(|lead| format!("lead: {lead}")));
    if !ws.tags.is_empty() {
        about.push(format!("tags: {}", ws.tags.join(", ")));
    }
    about
}

pub(super) fn cmd_status(engine: Engine, args: &StatusArgs) -> Result<Reply> {
    let tags = &tag_list(&args.tags)?;
    let leader = args.leader.as_deref();
    let pruned = engine.reconcile()?;
    if pruned > 0 {
        eprintln!(
            "{} pruned {} ghost workspace record(s) with missing directories",
            "!".yellow(),
            pruned
        );
    }

    let workspaces = engine.list()?;
    let last_merge = last_project_merge(&engine)?;
    // The rest only reads files, and an open database would lock out other commands.
    let _reading = engine.reading_lock()?;
    drop(engine);
    let mut shown = shown_workspaces(&workspaces);
    let hidden = workspaces.len() - shown.len();
    shown.retain(|w| selected(w, tags, leader));
    // Counting reads every workspace, so do it in parallel.
    let counts: Vec<Option<usize>> = shown.par_iter().map(|ws| changed_files(ws)).collect();

    let mut lines = vec![format!(
        "{:<16} {:<12} {:<10} {:<10} {}",
        "NAME".bold(),
        "STATUS".bold(),
        "AGE".bold(),
        "DELTA".bold(),
        "LINEAGE".bold()
    )];
    let mut rows = Vec::new();
    for (ws, changed) in shown.into_iter().zip(counts) {
        let behind = behind(ws, last_merge);
        rows.push(status_row(&workspaces, ws, changed, behind, args.full));
        lines.push(status_line(&workspaces, ws, changed, behind));
    }
    if hidden > 0 {
        lines.push(format!("{hidden} older merged workspaces not shown"));
    }
    if workspaces.is_empty() {
        lines = vec!["No workspaces. Create one with `shadow new <name>`.".into()];
    }
    Reply::list(&rows, lines)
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
pub(super) fn changed_files(ws: &Workspace) -> Option<usize> {
    if gone(ws) {
        return None;
    }
    Some(workspace_changes_quick(Path::new(&ws.path)).ok()?.len())
}

/// Where a workspace comes from: `main -> parent -> name`.
pub(super) fn describe_lineage(all: &[Workspace], ws: &Workspace) -> String {
    let mut chain = vec![ws.name.as_str()];
    let mut at = ws;
    while let Some(parent) = all.iter().find(|w| Some(w.id) == at.parent_id) {
        chain.push(&parent.name);
        at = parent;
    }
    chain.push("main");
    chain.reverse();
    chain.join(" -> ")
}

fn humanize_age(created: DateTime<Utc>) -> String {
    let secs = (Utc::now() - created).num_seconds().max(0);
    let units = [(86400, "d"), (3600, "h"), (60, "m")];
    match units.iter().find(|(size, _)| secs >= *size) {
        Some((size, unit)) => format!("{}{unit}", secs / size),
        None => format!("{secs}s"),
    }
}
