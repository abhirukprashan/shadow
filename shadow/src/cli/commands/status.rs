// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! `status`: the workspaces and how far each one is.

use super::*;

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

/// Whether a task has all of `tags` and, when given, is led by `leader`.
pub(super) fn selected(ws: &Workspace, tags: &[String], leader: Option<&str>) -> bool {
    tags.iter().all(|t| ws.tags.contains(t)) && leader.is_none_or(|l| same(ws.leader.as_deref(), l))
}

fn status_row(
    workspaces: &[Workspace],
    ws: &Workspace,
    last_merge: Option<DateTime<Utc>>,
    full: bool,
) -> serde_json::Value {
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
}

fn print_status_line(
    workspaces: &[Workspace],
    ws: &Workspace,
    changed: Option<usize>,
    behind: bool,
) {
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
    println!(
        "{:<16} {:<12} {:<10} {:<10} {}",
        format!("{}{owner}", ws.name),
        status,
        humanize_age(ws.created_at),
        delta,
        describe_lineage(workspaces, ws)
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

pub(super) fn cmd_status(engine: Engine, args: &StatusArgs) -> Result<()> {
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
    if args.json {
        let rows: Vec<_> = shown_workspaces(&workspaces)
            .into_iter()
            .filter(|w| selected(w, tags, leader))
            .collect::<Vec<_>>()
            .par_iter()
            .map(|ws| status_row(&workspaces, ws, last_merge, args.full))
            .collect();
        print_json(&rows)?;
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
        print_status_line(&workspaces, ws, count, behind(ws, last_merge));
    }
    if hidden > 0 {
        println!("{hidden} older merged workspaces not shown");
    }
    Ok(())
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
