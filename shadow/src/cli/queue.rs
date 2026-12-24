// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use crate::cli::commands::shorten;
use crate::engine::workspace::{Engine, check_lead, check_not_copy, same};
use crate::merger::conflicts;
use crate::storage::models::{TaskState, Workspace, WorkspaceStatus};
use anyhow::{Context, Result};
use colored::*;
use serde_json::json;
use std::time::Duration;

/// Merges still to do, kept in `.shadow/merge-queue.json` while one stops at a conflict.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Queue {
    pub(super) remaining: Vec<String>,
    pub(super) force: bool,
    pub(super) merged: Vec<String>,
    /// The `--check` command, kept so that `--continue` runs it too.
    #[serde(default)]
    pub(super) check: Option<String>,
    #[serde(default)]
    pub(super) check_timeout: u64,
}

/// The note a task gets when its check fails, in one line.
pub(super) fn check_note(result: &conflicts::CheckResult) -> String {
    note_text(&format!(
        "check `{}` failed with exit {}",
        result.command, result.exit_code
    ))
}

/// Text as one visible line of at most 200 characters, for a note.
pub(super) fn note_text(text: &str) -> String {
    let flat: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || crate::engine::workspace::hidden_char(c))
        .filter(|word| !word.is_empty())
        .collect();
    shorten(&flat.join(" "), 200)
}

pub(super) fn print_check_output(result: &conflicts::CheckResult) {
    let lines: Vec<&str> = result.output.lines().collect();
    for line in &lines[lines.len().saturating_sub(40)..] {
        eprintln!("  {line}");
    }
}

pub(super) fn check_row(name: &str, result: &conflicts::CheckResult) -> serde_json::Value {
    json!({
        "workspace": name,
        "command": result.command,
        "exit_code": result.exit_code,
        "output": result.output,
        "passed": result.passed,
    })
}

#[derive(serde::Serialize)]
pub(super) struct SentBack {
    pub(super) workspace: String,
    pub(super) reason: String,
}

/// The lead gate for each of `names` that is a workspace (names not found are left to the command).
pub(super) fn check_leads(
    engine: &Engine,
    names: &[String],
    agent: Option<&str>,
    chief: bool,
) -> Result<()> {
    for name in names {
        if let Ok(ws) = engine.find(name) {
            check_lead(&ws, agent, chief)?;
        }
    }
    Ok(())
}

pub(super) fn queue_path(engine: &Engine) -> std::path::PathBuf {
    engine.root().join(".shadow/merge-queue.json")
}

pub(super) fn load_queue(engine: &Engine) -> Result<Option<Queue>> {
    let path = queue_path(engine);
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read(&path)?;
    let queue = serde_json::from_slice(&raw).with_context(|| {
        format!(
            "cannot read {}; delete it to forget the merge",
            path.display()
        )
    })?;
    Ok(Some(queue))
}

/// Claim the queue file before the first merge, so that a second queue cannot run at once.
pub(super) fn create_queue(engine: &Engine, queue: &Queue) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(queue_path(engine))
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => anyhow::anyhow!(
                "a merge of several workspaces is in progress; --continue or --abort it first"
            ),
            _ => e.into(),
        })?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(queue)?)?;
    Ok(())
}

pub(super) fn save_queue(engine: &Engine, queue: &Queue) -> Result<()> {
    let path = queue_path(engine);
    crate::co_w::fs_utils::write_atomic(&path, &serde_json::to_vec_pretty(queue)?)?;
    Ok(())
}

/// Refuse names that cannot merge: unknown, a review copy, or not ready (unless `force`).
pub(super) fn check_merge_names(
    engine: &Engine,
    names: &[String],
    force: bool,
    agent: Option<&str>,
    chief: bool,
) -> Result<()> {
    for name in names {
        let ws = engine.find(name)?;
        check_not_copy(&ws)?;
        check_lead(&ws, agent, chief)?;
        if force {
            continue;
        }
        match ws.state {
            Some(TaskState::Working) => anyhow::bail!(
                "'{name}' is still working; wait for `shadow promote`, or use --force"
            ),
            Some(TaskState::Review) => {
                anyhow::bail!("'{name}' is in review; wait for `shadow approve`, or use --force")
            }
            Some(TaskState::Failed) => anyhow::bail!("'{name}' failed; merge it only with --force"),
            Some(TaskState::Approved) => anyhow::ensure!(
                !engine.changed_since_review(&ws)?,
                "'{name}' changed after approval; demote and promote it again, or use --force"
            ),
            None => {}
        }
    }
    Ok(())
}

/// An approved task whose files changed after review: the queue sends it back.
pub(super) fn changed_after_approval(engine: &Engine, name: &str) -> bool {
    engine.find(name).is_ok_and(|ws| {
        ws.state == Some(TaskState::Approved) && engine.changed_since_review(&ws).unwrap_or(true)
    })
}

/// Approved tasks, in the order they were approved (ties by when they were made).
pub(super) fn approved_queue(
    engine: &Engine,
    agent: Option<&str>,
    chief: bool,
) -> Result<Vec<String>> {
    let mut tasks: Vec<Workspace> = engine
        .list()?
        .into_iter()
        .filter(|w| {
            w.status == WorkspaceStatus::Active
                && w.review_of.is_none()
                && w.state == Some(TaskState::Approved)
                && (chief
                    || agent.is_none_or(|a| w.leader.is_none() || same(w.leader.as_deref(), a)))
        })
        .collect();
    tasks.sort_by_key(|w| (w.state_at, w.created_at));
    Ok(tasks.into_iter().map(|w| w.name).collect())
}

/// What each merge would do against the project as it is now (not cumulative).
pub(super) fn preview_queue(engine: &Engine, names: &[String], json: bool) -> Result<()> {
    let mut previews = Vec::new();
    for name in names {
        previews.push((name, conflicts::promote(engine, name, true)?));
    }
    if json {
        let rows: Vec<_> = previews
            .iter()
            .map(|(name, report)| json!({"workspace": name, "report": report}))
            .collect();
        println!("{}", json!({"previews": rows}));
        return Ok(());
    }
    for (name, report) in &previews {
        if report.clean {
            println!(
                "'{name}' would apply {} file(s), {} deletion(s)",
                report.written.len(),
                report.deleted.len()
            );
        } else {
            println!(
                "'{name}' would conflict in {} file(s)",
                report.conflicts.len()
            );
        }
    }
    println!("nothing was changed; each is compared with the project as it is now, not cumulative");
    Ok(())
}

/// Why a task went back to work, in one line it can carry.
pub(super) fn sent_back_reason(paths: &[String]) -> String {
    let mut shown = paths.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > 3 {
        shown += &format!(" and {} more", paths.len() - 3);
    }
    note_text(&format!(
        "conflicts with the project in {shown}; sync, fix and promote again"
    ))
}

/// Lock held while a queue runs, so a single merge can tell a running queue from a paused one.
fn running_lock(engine: &Engine) -> std::path::PathBuf {
    engine.root().join(".shadow/queue-running.lock")
}

/// Whether a queue is running now (not merely paused on a conflict).
pub(super) fn queue_running(engine: &Engine) -> Result<bool> {
    let file = std::fs::File::create(running_lock(engine))?;
    Ok(file.try_lock().is_err())
}

/// Merge the queue in order. A task that conflicts is sent back; a plain workspace stops the queue.
pub(super) fn run_queue(
    engine: &Engine,
    mut queue: Queue,
    json: bool,
    agent: Option<&str>,
    chief: bool,
) -> Result<()> {
    let _running = std::fs::File::create(running_lock(engine))?;
    _running.lock()?;
    let mut sent_back = Vec::new();
    let mut skipped = Vec::new();
    let mut checks = Vec::new();
    let mut stop = None;
    let command = queue.check.clone();
    let check = command.as_deref().map(|command| conflicts::Check {
        command,
        timeout: Duration::from_secs(queue.check_timeout),
    });
    let outcome = drive_queue(
        engine,
        &mut queue,
        &mut Run {
            sent_back: &mut sent_back,
            skipped: &mut skipped,
            checks: &mut checks,
            stop: &mut stop,
        },
        check.as_ref(),
        agent,
        chief,
    );
    // A stopped queue keeps only what can still merge, so that --continue does not trip over the rest.
    queue.remaining.retain(|name| engine.find(name).is_ok());
    // A check that stopped the queue before its first merge leaves nothing to continue.
    let rerun =
        queue.merged.is_empty() && matches!(&outcome, Err(e) if e.is::<conflicts::CheckStopped>());
    if queue.remaining.is_empty() || rerun {
        let _ = std::fs::remove_file(queue_path(engine));
    } else {
        save_queue(engine, &queue)?;
    }
    if let Err(e) = outcome {
        let text = format!("{e:#}");
        if rerun {
            anyhow::bail!("{text}; run the merge again");
        }
        if queue.remaining.is_empty() || text.contains("merge --continue") {
            return Err(e);
        }
        anyhow::bail!("{text}; run `shadow merge --continue` (or `--abort`)");
    }

    let conflict = stop
        .as_ref()
        .map(|(name, paths)| json!({"workspace": name, "conflicts": paths}));
    if json {
        println!(
            "{}",
            json!({"merged": queue.merged, "sent_back": sent_back, "skipped": skipped, "conflict": conflict, "remaining": queue.remaining, "checks": checks})
        );
        if stop.is_some() {
            std::process::exit(1);
        }
        return Ok(());
    }
    for s in &skipped {
        println!("{} skipped '{}': {}", "!".yellow(), s.workspace, s.reason);
    }
    for s in &sent_back {
        println!("{} sent back '{}': {}", "!".yellow(), s.workspace, s.reason);
    }
    if let Some((name, paths)) = &stop {
        for path in paths {
            eprintln!("  {} {}", "!".yellow(), path.bold());
        }
        anyhow::bail!(
            "merge of '{name}' stopped at {} conflict(s); resolve them with `shadow conflicts` and \
             `shadow resolve`, then `shadow merge --continue` (or `--abort`)",
            paths.len()
        );
    }
    println!(
        "{} merged {}: {}",
        "✓".green(),
        queue.merged.len(),
        queue.merged.join(", ")
    );
    Ok(())
}

/// What a queue run reports besides the queue itself.
pub(super) struct Run<'a> {
    pub(super) sent_back: &'a mut Vec<SentBack>,
    pub(super) skipped: &'a mut Vec<SentBack>,
    pub(super) checks: &'a mut Vec<serde_json::Value>,
    pub(super) stop: &'a mut Option<(String, Vec<String>)>,
}

pub(super) fn drive_queue(
    engine: &Engine,
    queue: &mut Queue,
    run: &mut Run,
    check: Option<&conflicts::Check>,
    agent: Option<&str>,
    chief: bool,
) -> Result<()> {
    while let Some(name) = queue.remaining.first().cloned() {
        if !queue.force && changed_after_approval(engine, &name) {
            let note = format!("'{name}' changed after approval; promote it again");
            let ws = engine.find(&name)?;
            engine.send_back(&ws, None, &note, "sent_back")?;
            run.sent_back.push(SentBack {
                workspace: name,
                reason: note,
            });
            pop(engine, queue)?;
            continue;
        }
        // Checked again now: a reviewer may have demoted or dropped it since the queue was made.
        if let Err(e) = check_merge_names(
            engine,
            std::slice::from_ref(&name),
            queue.force,
            agent,
            chief,
        ) {
            run.skipped.push(SentBack {
                workspace: name,
                reason: note_text(&format!("{e:#}")),
            });
            pop(engine, queue)?;
            continue;
        }
        let result = conflicts::promote_checked(engine, &name, false, check, &|| {
            check_merge_names(
                engine,
                std::slice::from_ref(&name),
                queue.force,
                agent,
                chief,
            )
        });
        // Only its worker can move or undo the files, so the tasks behind it go on.
        if let Err(e) = &result
            && e.is::<conflicts::LeftOut>()
            && let ws = engine.find(&name)?
            && matches!(ws.state, Some(TaskState::Review | TaskState::Approved))
        {
            let reason = note_text(&format!("{e:#}"));
            engine.send_back(&ws, None, &reason, "sent_back")?;
            run.sent_back.push(SentBack {
                workspace: name,
                reason,
            });
            pop(engine, queue)?;
            continue;
        }
        let report = result?;
        if let Some(result) = &report.check {
            run.checks.push(check_row(&name, result));
        }
        if let Some(result) = report.check.as_ref().filter(|c| !c.passed) {
            let note = check_note(result);
            let ws = engine.find(&name)?;
            let text = format!("`{}` exited {}", result.command, result.exit_code);
            engine.log_event("check_failed", &ws, None, &text);
            if !matches!(ws.state, Some(TaskState::Review | TaskState::Approved)) {
                print_check_output(result);
                let message = format!("'{name}': {note}; nothing was merged");
                return Err(conflicts::CheckStopped::stop(message));
            }
            engine.send_back(&ws, None, &note, "sent_back")?;
            run.sent_back.push(SentBack {
                workspace: name,
                reason: note,
            });
            pop(engine, queue)?;
            continue;
        }
        if report.clean {
            engine.note_merged(&name, agent, "merged into the project")?;
            queue.merged.push(name);
            pop(engine, queue)?;
            continue;
        }
        let paths: Vec<String> = report.conflicts.iter().map(|c| c.path.clone()).collect();
        let ws = engine.find(&name)?;
        if ws.state.is_none() {
            *run.stop = Some((name, paths));
            return Ok(());
        }
        let reason = sent_back_reason(&paths);
        conflicts::abort(engine, &name)?;
        engine.send_back(&ws, None, &reason, "sent_back")?;
        run.sent_back.push(SentBack {
            workspace: name,
            reason,
        });
        pop(engine, queue)?;
    }
    Ok(())
}

/// Take the first name off the queue and save the queue, so that it survives a stop.
pub(super) fn pop(engine: &Engine, queue: &mut Queue) -> Result<()> {
    queue.remaining.remove(0);
    save_queue(engine, queue)
}

pub(super) fn abort_queue(engine: &Engine, queue: Queue, json: bool) -> Result<()> {
    // The running queue saves its file after every task, so removing it would not stop it.
    anyhow::ensure!(
        !queue_running(engine)?,
        "a queue is running now; wait for it to stop"
    );
    let first = queue.remaining.first().cloned();
    if let Some(name) = &first
        && let Err(e) = conflicts::abort(engine, name)
    {
        eprintln!(
            "warning: could not clear the conflicts of '{name}' ({e:#}); the queue is removed anyway"
        );
    }
    std::fs::remove_file(queue_path(engine))?;
    let rest: Vec<&String> = queue.remaining.iter().skip(1).collect();
    if json {
        println!(
            "{}",
            json!({"aborted": first, "merged": queue.merged, "remaining": rest})
        );
        return Ok(());
    }
    if let Some(name) = &first {
        println!(
            "{} stopped the merge of '{name}' and the rest of the queue",
            "✓".green()
        );
    }
    if !queue.merged.is_empty() {
        println!(
            "merged so far stay in the project: {} (take the latest back with `shadow undo`, an older one with `shadow revert <ws>`)",
            queue.merged.join(", ")
        );
    }
    Ok(())
}
