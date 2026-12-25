// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Merging, syncing, reverting, and the conflicts they leave.

use super::*;

/// How long a merge check may run when no `--check-timeout` is given.
const CHECK_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) fn cmd_merge(engine: &Engine, args: &MergeArgs) -> Result<()> {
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
            return abort_queue(engine, queue, args.json);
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
fn merge_queue(engine: &Engine, args: &MergeArgs) -> Result<()> {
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
        show(
            args.json,
            json!({"merged": [], "sent_back": [], "conflict": null, "remaining": []}),
            "nothing approved to merge".to_string(),
        );
        return Ok(());
    }
    for (i, name) in names.iter().enumerate() {
        anyhow::ensure!(!names[..i].contains(name), "'{name}' is listed twice");
    }
    if args.dry_run {
        return preview_queue(engine, &names, args.json);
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
fn abort_merge(engine: &Engine, args: &MergeArgs) -> Result<()> {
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
    show(
        args.json,
        json!({"merge": key, "aborted": aborted, "dropped": dropped}),
        text,
    );
    Ok(())
}

/// Merge one workspace into the project, or two into a new one.
fn merge_now(engine: &Engine, args: &MergeArgs) -> Result<()> {
    let mergeable = || check_merge_names(engine, &args.workspaces, args.force);
    if !args.dry_run {
        mergeable()?;
    }
    let report = match (&args.workspaces[..], args.out.as_deref()) {
        ([name], None) => {
            let check = check_of(&args.check, args.check_timeout);
            conflicts::promote_checked(engine, name, args.dry_run, check.as_ref(), &mergeable)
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
        if args.json {
            print_json(&report)?;
            std::process::exit(1);
        }
        print_check_output(result);
        anyhow::bail!("{note}; nothing was merged");
    }
    if !args.dry_run && report.clean && args.out.is_none() {
        engine.note_merged(&args.workspaces[0])?;
    }

    if args.json {
        print_json(&report)?;
        // The report already says what conflicted; a second error object would not be one value.
        if !report.clean {
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.dry_run {
        return print_preview(&report);
    }
    print_merge(&report)
}

fn check_of(command: &Option<String>, timeout: Option<Duration>) -> Option<conflicts::Check<'_>> {
    command.as_deref().map(|command| conflicts::Check {
        command,
        timeout: timeout.unwrap_or(CHECK_TIMEOUT),
    })
}

/// Say what a dry run found; an error if the merge would conflict.
fn print_preview(report: &MergeReport) -> Result<()> {
    if report.clean {
        println!(
            "would apply {} file(s), {} deletion(s)",
            report.written.len(),
            report.deleted.len(),
        );
        for path in &report.written {
            println!("  + {path}");
        }
        for path in &report.deleted {
            println!("  - {path}");
        }
    }
    for conflict in &report.conflicts {
        println!("  ! {} would conflict", conflict.path);
    }
    println!("nothing was changed");
    anyhow::ensure!(
        report.clean,
        "{} would conflict in {} file(s)",
        report.kind.as_str(),
        report.conflicts.len()
    );
    Ok(())
}

/// Say what a merge did; an error if it stopped at conflicts, so that scripts notice.
fn print_merge(report: &MergeReport) -> Result<()> {
    let verb = report.kind.as_str();
    if report.clean {
        let dest = match &report.output_workspace {
            Some(name) => format!("new workspace '{name}'"),
            None => "the project root".to_string(),
        };
        println!(
            "{} {verb}: applied {} file(s), {} deletion(s) into {dest}",
            "✓".green(),
            report.written.len(),
            report.deleted.len(),
        );
        return Ok(());
    }

    let headless = env::var_os("SHADOW_HEADLESS").is_some() || !std::io::stdout().is_terminal();
    if !headless {
        report.conflicts.iter().for_each(print_conflict);
    }
    if let Some(path) = &report.conflicts_json {
        eprintln!("  conflicts manifest: {}", path.display());
    }
    anyhow::bail!(
        "{verb} aborted: {} conflicted file(s); target left untouched",
        report.conflicts.len()
    )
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

pub(super) fn cmd_conflicts(engine: &Engine, args: &ConflictsArgs) -> Result<()> {
    let rows = conflicts::pending(engine, args.name.as_deref())?;
    if args.json {
        print_json(&rows)?;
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

pub(super) fn cmd_resolve(engine: &Engine, args: &ResolveArgs) -> Result<()> {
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
    done(
        args.json,
        json!({"name": name, "path": path, "take": take}),
        text,
    );
    Ok(())
}

pub(super) fn cmd_sync(engine: &Engine, args: &SyncArgs) -> Result<()> {
    let json = args.json;
    if args.all {
        return cmd_sync_all(engine, json);
    }
    let name = args
        .name
        .as_deref()
        .context("sync needs a workspace name, or --all")?;
    let ws = engine.find(name)?;
    engine.check_lead_or_owner(&ws)?;
    if args.clean_only {
        return cmd_sync_clean(engine, name, json);
    }
    let report = conflicts::sync(engine, name)?;
    if json {
        print_json(&report)?;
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
fn cmd_sync_all(engine: &Engine, json: bool) -> Result<()> {
    let mut synced: Vec<(String, Vec<String>)> = Vec::new();
    let mut needs_sync: Vec<(String, Vec<String>)> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for ws in engine.list()? {
        if ws.status != WorkspaceStatus::Active || ws.review_of.is_some() {
            continue;
        }
        // Stacked, frozen and busy tasks are refused by sync_clean, which reports them as skipped.
        if let Err(e) = engine.check_lead(&ws) {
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

/// Name the command to repeat after a check stopped a merge or a revert.
fn again(e: anyhow::Error, what: &str) -> anyhow::Error {
    match e.is::<conflicts::CheckStopped>() {
        true => anyhow::anyhow!("{e:#}; run the {what} again"),
        false => e,
    }
}

pub(super) fn cmd_revert(engine: &Engine, args: &RevertArgs) -> Result<()> {
    let (name, op) = (args.name.as_deref(), args.op.as_deref());
    let target = match (name, op) {
        (Some(name), _) => name.to_string(),
        (None, Some(op)) => conflicts::op_workspace(engine, op)?,
        (None, None) => anyhow::bail!("name a workspace, or give --op <id>"),
    };
    // A revert copy is internal and has no lead: only a listed workspace has one to check.
    if let Ok(ws) = latest_record(engine, &target) {
        engine.check_lead(&ws)?;
    }
    let check = check_of(&args.check, args.check_timeout);
    let report = match (op, args.sync, name) {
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
            print_json(&report)?;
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
        print_json(&report)?;
        return Ok(());
    }
    let what = name.or(op).unwrap_or_default();
    println!(
        "{} reverted '{what}': {} file(s) back, {} removed",
        "✓".green(),
        report.written.len(),
        report.deleted.len()
    );
    Ok(())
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
