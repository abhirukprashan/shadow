// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Merging, syncing, reverting, and the conflicts they leave.

use super::*;

/// How long a merge check may run when no `--check-timeout` is given.
const CHECK_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) fn cmd_merge(engine: &Engine, args: &MergeArgs) -> Result<Reply> {
    anyhow::ensure!(
        args.check.is_none() || args.out.is_none(),
        "--check works with merges into the project, not with --out"
    );
    anyhow::ensure!(
        !(args.dry_run && args.check.is_some()),
        "--check does not run in a dry run"
    );
    if args.resume {
        let queue = load_queue(engine)?.context("no merge to continue")?;
        check_leads(engine, &queue.remaining)?;
        return run_queue(engine, queue, args.json);
    }
    let queued = args.approved || (args.workspaces.len() > 1 && args.out.is_none());
    if args.abort && (queued || args.workspaces.is_empty()) {
        if let Some(queue) = load_queue(engine)? {
            // shortcut: a bare --abort skips the lead check; add it when a lead needs that.
            if queued {
                check_leads(engine, &queue.remaining)?;
            }
            return abort_queue(engine, queue);
        }
        anyhow::ensure!(
            !queued,
            "nothing to abort: no merge of several workspaces is in progress"
        );
    }
    // A single merge may run beside a running queue: it takes the merge turn like any merge.
    if !args.dry_run && queue_path(engine).exists() && (queued || !queue_running(engine)?) {
        anyhow::bail!(
            "a merge of several workspaces is in progress; --continue or --abort it first"
        );
    }
    if queued {
        merge_queue(engine, args)
    } else if args.abort {
        abort_merge(engine, args)
    } else {
        merge_now(engine, args)
    }
}

/// Merge several workspaces, one after another.
fn merge_queue(engine: &Engine, args: &MergeArgs) -> Result<Reply> {
    anyhow::ensure!(
        args.out.is_none(),
        "several workspaces merge one after another; --out is for two"
    );
    let names = if args.approved {
        anyhow::ensure!(
            args.workspaces.is_empty(),
            "--approved takes no workspace names"
        );
        approved_queue(engine)?
    } else {
        args.workspaces.clone()
    };
    if names.is_empty() {
        return Ok(Reply::new(
            json!({"merged": [], "sent_back": [], "conflict": null, "remaining": []}),
            "nothing approved to merge",
        ));
    }
    for (i, name) in names.iter().enumerate() {
        anyhow::ensure!(!names[..i].contains(name), "'{name}' is listed twice");
    }
    if args.dry_run {
        return preview_queue(engine, &names);
    }
    check_merge_names(engine, &names, args.force)?;
    let queue = Queue {
        remaining: names,
        force: args.force,
        merged: Vec::new(),
        check: args.check.clone(),
        check_timeout: args.check_timeout.unwrap_or(CHECK_TIMEOUT).as_secs(),
    };
    create_queue(engine, &queue)?;
    run_queue(engine, queue, args.json)
}

/// Forget the pending conflicts of a merge.
fn abort_merge(engine: &Engine, args: &MergeArgs) -> Result<Reply> {
    let key = match (&args.workspaces[..], &args.out) {
        ([one], None) => one.clone(),
        ([a, b], Some(_)) => format!("{a}+{b}"),
        _ => anyhow::bail!(
            "usage: shadow merge <ws> --abort | shadow merge <ws1> <ws2> --out <new> --abort"
        ),
    };
    check_leads(engine, &args.workspaces)?;
    let aborted = conflicts::abort(engine, &key)?;
    // A revert copy with conflicts is only for settling them: drop it with them.
    let dropped = key.starts_with("revert-") && engine.find(&key).is_ok();
    if dropped {
        engine.drop(&key)?;
    }
    let copy = if dropped { " and dropped its copy" } else { "" };
    let text = match aborted {
        true => format!(
            "{} aborted the merge of '{key}'{copy}; nothing was changed",
            "✓".green()
        ),
        false => format!("No conflicts pending for '{key}'."),
    };
    Ok(Reply::new(
        json!({"merge": key, "aborted": aborted, "dropped": dropped}),
        text,
    ))
}

/// Merge one workspace into the project, or two into a new one.
fn merge_now(engine: &Engine, args: &MergeArgs) -> Result<Reply> {
    let mergeable = || check_merge_names(engine, &args.workspaces, args.force);
    if !args.dry_run {
        mergeable()?;
    }
    let report = match (&args.workspaces[..], args.out.as_deref()) {
        ([name], None) => {
            let check = check_of(&args.check, args.check_timeout);
            let mode = match args.dry_run {
                true => conflicts::Mode::Preview,
                false => conflicts::Mode::Apply(check.as_ref()),
            };
            conflicts::promote_checked(engine, name, mode, &mergeable)
                .map_err(|e| again(e, "merge"))?
        }
        ([a, b], Some(out)) => {
            warn_if_large(engine);
            conflicts::integrate(engine, a, b, out, args.dry_run)?
        }
        ([_], Some(_)) => anyhow::bail!("--out requires two source workspaces"),
        _ => anyhow::bail!("usage: shadow merge <ws> | shadow merge <ws1> <ws2> --out <new>"),
    };
    if let Some(result) = report.check.as_ref().filter(|c| !c.passed) {
        let note = check_note(result);
        let ws = engine.find(&args.workspaces[0])?;
        if matches!(ws.state, Some(TaskState::Review | TaskState::Approved)) {
            engine.send_back(&ws, None, &note, "demoted")?;
        }
        if !args.json {
            print_check_output(result);
        }
        let error = format!("{note}; nothing was merged");
        return Ok(Reply::list(&report, Vec::new())?.failed(error));
    }
    if !args.dry_run && report.clean && args.out.is_none() {
        engine.note_merged(&args.workspaces[0])?;
    }

    if args.dry_run {
        return preview(&report);
    }
    if !report.clean && !args.json {
        print_conflicts(&report);
    }
    merged(&report)
}

fn check_of(command: &Option<String>, timeout: Option<Duration>) -> Option<conflicts::Check<'_>> {
    command.as_deref().map(|command| conflicts::Check {
        command,
        timeout: timeout.unwrap_or(CHECK_TIMEOUT),
    })
}

/// What a dry run found; it failed if the merge would conflict.
fn preview(report: &MergeReport) -> Result<Reply> {
    let mut lines = Vec::new();
    if report.clean {
        lines.push(format!(
            "would apply {} file(s), {} deletion(s)",
            report.written.len(),
            report.deleted.len(),
        ));
        lines.extend(report.written.iter().map(|path| format!("  + {path}")));
        lines.extend(report.deleted.iter().map(|path| format!("  - {path}")));
    }
    for conflict in &report.conflicts {
        lines.push(format!("  ! {} would conflict", conflict.path));
    }
    lines.push("nothing was changed".into());
    let reply = Reply::list(report, lines)?;
    Ok(match report.clean {
        true => reply,
        false => reply.failed(format!(
            "{} would conflict in {} file(s)",
            report.kind.as_str(),
            report.conflicts.len()
        )),
    })
}

/// What a merge did; it failed if it stopped at conflicts, so that scripts notice.
fn merged(report: &MergeReport) -> Result<Reply> {
    let verb = report.kind.as_str();
    if !report.clean {
        return Ok(Reply::list(report, Vec::new())?.failed(format!(
            "{verb} aborted: {} conflicted file(s); target left untouched",
            report.conflicts.len()
        )));
    }
    let dest = match &report.output_workspace {
        Some(name) => format!("new workspace '{name}'"),
        None => "the project root".to_string(),
    };
    let line = format!(
        "{} {verb}: applied {} file(s), {} deletion(s) into {dest}",
        "✓".green(),
        report.written.len(),
        report.deleted.len(),
    );
    Reply::list(report, vec![line])
}

fn print_conflicts(report: &MergeReport) {
    let headless = env::var_os("SHADOW_HEADLESS").is_some() || !std::io::stdout().is_terminal();
    if !headless {
        report.conflicts.iter().for_each(print_conflict);
    }
    if let Some(path) = &report.conflicts_json {
        eprintln!("  conflicts manifest: {}", path.display());
    }
}

fn print_conflict(conflict: &FileConflict) {
    eprintln!("  {} {}", "!".yellow(), conflict.path.bold());
    for h in &conflict.hunks {
        eprintln!(
            "      conflict at ours lines {}-{} vs theirs lines {}-{}",
            h.ours_start, h.ours_end, h.theirs_start, h.theirs_end
        );
    }
    eprintln!(
        "      staged with markers: {}",
        conflict.staged_path.display()
    );
    if let Some(command) = editor_suggestion(conflict) {
        eprintln!("      resolve with: {command}");
    }
}

/// Build an editor invocation that jumps to the first conflicted hunk.
fn editor_suggestion(conflict: &FileConflict) -> Option<String> {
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
pub(super) fn first_marker_line(text: &str) -> usize {
    text.lines()
        .position(|l| l.starts_with("<<<<<<< "))
        .map_or(1, |i| i + 1)
}

pub(super) fn cmd_conflicts(engine: &Engine, args: &ConflictsArgs) -> Result<Reply> {
    let rows = conflicts::pending(engine, args.name.as_deref())?;
    let mut lines = Vec::new();
    for r in &rows {
        let state = match r.resolved {
            true => "resolved".green(),
            false => "unresolved".yellow(),
        };
        let path = r.path.bold();
        lines.push(format!(
            "{} {path} ({state}) staged: {}",
            r.merge, r.staged_path
        ));
    }
    if lines.is_empty() {
        lines.push("No conflicts pending.".into());
    }
    Reply::list(&rows, lines)
}

pub(super) fn cmd_resolve(engine: &Engine, args: &ResolveArgs) -> Result<Reply> {
    let ResolveArgs {
        name, path, take, ..
    } = args;
    // A merge of two workspaces is keyed `a+b`.
    for part in name.split('+') {
        engine.check_lead_or_owner(&engine.find(part)?)?;
    }
    conflicts::take_side(engine, name, path, take)?;
    let text = match take.as_str() {
        "edited" => format!("kept your edited '{path}'"),
        _ => format!("staged '{path}' now holds {take}'s version"),
    };
    Ok(Reply::done(
        json!({"name": name, "path": path, "take": take}),
        text,
    ))
}

pub(super) fn cmd_sync(engine: &Engine, args: &SyncArgs) -> Result<Reply> {
    if args.all {
        return cmd_sync_all(engine);
    }
    let name = args
        .name
        .as_deref()
        .context("sync needs a workspace name, or --all")?;
    let ws = engine.find(name)?;
    engine.check_lead_or_owner(&ws)?;
    if args.clean_only {
        return cmd_sync_clean(engine, name);
    }
    let report = conflicts::sync(engine, name)?;
    let (clean, count) = (report.conflicts.is_empty(), report.conflicts.len());
    let mut lines = vec![format!(
        "{} synced {} file(s) from the project, {count} conflict(s)",
        if clean { "✓".green() } else { "!".yellow() },
        report.updated.len(),
    )];
    for path in &report.conflicts {
        lines.push(format!("  {} {}", "!".yellow(), path.bold()));
    }
    let reply = Reply::list(&report, lines)?;
    if clean {
        return Ok(reply);
    }
    let next = match ws.state {
        Some(_) => format!(
            "resolve them (`shadow resolve {name} <file> --take edited|workspace|project`), then promote"
        ),
        None => "resolve them, then merge".to_string(),
    };
    Ok(reply.failed(format!("sync left {count} conflicted file(s); {next}")))
}

fn cmd_sync_clean(engine: &Engine, name: &str) -> Result<Reply> {
    Ok(match conflicts::sync_clean(engine, name)? {
        CleanSync::Updated(files) => {
            let mut text = format!("synced '{name}': {} file(s)", files.len());
            for file in &files {
                text += &format!("\n  {file}");
            }
            Reply::done(json!({"synced": files, "needs_sync": []}), text)
        }
        CleanSync::Conflicts(paths) => {
            let listed = paths.join(", ");
            Reply::new(json!({"synced": [], "needs_sync": paths}), "").failed(format!(
                "'{name}' conflicts with the project in {listed}; nothing changed"
            ))
        }
    })
}

/// Clean-sync every idle active task; the ones that cannot sync cleanly are reported, not touched.
fn cmd_sync_all(engine: &Engine) -> Result<Reply> {
    // Each entry is its JSON and its line of text.
    let (mut synced, mut needs_sync, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
    for ws in engine.list()? {
        if ws.status != WorkspaceStatus::Active || ws.review_of.is_some() {
            continue;
        }
        let name = &ws.name;
        // Stacked, frozen and busy tasks are refused by sync_clean.
        let result = engine
            .check_lead(&ws)
            .and_then(|()| conflicts::sync_clean(engine, name));
        match result {
            Ok(CleanSync::Updated(files)) if files.is_empty() => {}
            Ok(CleanSync::Updated(files)) => synced.push((
                json!({"workspace": name, "files": files}),
                format!("updated: {name} ({} files)", files.len()),
            )),
            Ok(CleanSync::Conflicts(paths)) => needs_sync.push((
                json!({"workspace": name, "conflicts": paths}),
                format!(
                    "needs sync (conflicts, left as it was): {name}: {}",
                    paths.join(", ")
                ),
            )),
            Err(e) => skipped.push((
                json!({"workspace": name, "reason": e.to_string()}),
                format!("skipped: {name}: {e}"),
            )),
        }
    }
    let [synced, needs_sync, skipped]: [(Vec<_>, Vec<_>); 3] =
        [synced, needs_sync, skipped].map(|entries| entries.into_iter().unzip());
    Ok(Reply::new(
        json!({"synced": synced.0, "needs_sync": needs_sync.0, "skipped": skipped.0}),
        [synced.1, needs_sync.1, skipped.1].concat().join("\n"),
    ))
}

/// Name the command to repeat after a check stopped a merge or a revert.
fn again(e: anyhow::Error, what: &str) -> anyhow::Error {
    match e.is::<conflicts::CheckStopped>() {
        true => anyhow::anyhow!("{e:#}; run the {what} again"),
        false => e,
    }
}

pub(super) fn cmd_revert(engine: &Engine, args: &RevertArgs) -> Result<Reply> {
    let (name, op) = (args.name.as_deref(), args.op.as_deref());
    let what = name.or(op).context("name a workspace, or give --op <id>")?;
    let target = match name {
        Some(name) => name.to_string(),
        None => conflicts::op_workspace(engine, what)?,
    };
    // A revert copy is internal and has no lead: only a listed workspace has one to check.
    if let Ok(ws) = latest_record(engine, &target) {
        engine.check_lead(&ws)?;
    }
    let check = check_of(&args.check, args.check_timeout);
    let report = match op {
        Some(op) => conflicts::revert_op(engine, op, check.as_ref()),
        None if args.sync => conflicts::revert_sync(engine, what),
        None => conflicts::revert(engine, what, check.as_ref()),
    }
    .map_err(|e| again(e, "revert"))?;
    if let Some(copy) = report
        .conflict_workspace
        .as_deref()
        .filter(|_| !report.clean)
    {
        let files: Vec<&str> = report.conflicts.iter().map(|c| c.path.as_str()).collect();
        return Ok(Reply::list(&report, Vec::new())?.failed(format!(
            "the revert conflicts with the project in {}; nothing was reverted. Resolve them with \
             `shadow conflicts {copy}` and `shadow resolve {copy} <path> --take ...`, then \
             `shadow merge {copy}` (or `shadow merge {copy} --abort`, which also drops the copy)",
            files.join(", ")
        )));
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
    let line = format!(
        "{} reverted '{what}': {} file(s) back, {} removed",
        "✓".green(),
        report.written.len(),
        report.deleted.len()
    );
    Reply::list(&report, vec![line])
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
