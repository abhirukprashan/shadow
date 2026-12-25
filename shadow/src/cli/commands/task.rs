// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Tasks: making, claiming and moving them on.

use super::*;

pub(super) fn cmd_new(engine: &Engine, args: NewArgs) -> Result<()> {
    let brief = match args.brief_file {
        Some(path) => Some(
            std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?,
        ),
        None => args.brief,
    };
    let details = Details {
        owner: args.owner,
        description: args.description,
        state: args.task.then_some(TaskState::Working),
        brief,
        reviews: args.reviews,
        leader: engine.actor().filter(|_| args.task).map(String::from),
        tags: tag_list(&args.tags)?,
        ..Details::default()
    };
    warn_if_large(engine);
    let parent = args.parent.as_deref();
    let ws = engine.create_with(&args.name, parent, &details, |_| Ok(()))?;
    if args.json {
        println!(
            "{}",
            json!({"name": ws.name, "path": ws.path, "parent": parent, "owner": ws.owner, "description": ws.description})
        );
        return Ok(());
    }
    let lineage = describe_lineage(&engine.list().unwrap_or_default(), &ws);
    println!(
        "{} created workspace '{}' ({lineage})",
        "✓".green(),
        ws.name
    );
    println!("  path: {}", ws.path);
    Ok(())
}

/// Warn on stderr when the project is large. Never asks: scripts and agents run this.
pub(super) fn warn_if_large(engine: &Engine) {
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

/// Above either of these, `new` warns that every workspace is a big copy.
const WARN_TREE_BYTES: u64 = 1 << 30; // 1 GiB
const WARN_TREE_FILES: u64 = 50_000;

pub(super) fn humanize_bytes(bytes: u64) -> String {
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

pub(super) fn cmd_promote(engine: &Engine, ws: &Workspace, args: &PromoteArgs) -> Result<()> {
    let ws = engine.promote(ws, &args.message)?;
    if args.json {
        print_step(&ws, &args.message, true);
        return Ok(());
    }
    let changes = workspace_changes(Path::new(&ws.path))?;
    let files: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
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

pub(super) fn cmd_approve(engine: &Engine, args: &ApproveArgs) -> Result<()> {
    let ws = engine.approve(&engine.find(&args.name)?, &args.message)?;
    print_step(&ws, &args.message, args.json);
    Ok(())
}

pub(super) fn cmd_demote(engine: &Engine, args: &DemoteArgs) -> Result<()> {
    let ws = engine.find(&args.name)?;
    if !same(ws.reviewer.as_deref(), engine.actor().unwrap_or_default()) {
        engine.check_lead(&ws)?;
    }
    let ws = engine.demote(&ws, &args.message)?;
    print_step(&ws, &args.message, args.json);
    Ok(())
}

pub(super) fn cmd_fail(engine: &Engine, ws: &Workspace, args: &FailArgs) -> Result<()> {
    let ws = engine.fail(ws, &args.message)?;
    print_step(&ws, &args.message, args.json);
    Ok(())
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

pub(super) fn cmd_release(engine: &Engine, args: &ReleaseArgs) -> Result<()> {
    let ws = engine.release(&engine.find(&args.name)?, &args.message)?;
    done(
        args.json,
        json!({"name": ws.name, "state": ws.state.map(TaskState::as_str), "message": args.message}),
        format!("released '{}': {}", ws.name, args.message),
    );
    Ok(())
}

pub(super) fn cmd_reassign(engine: &Engine, args: &ReassignArgs) -> Result<()> {
    let ws = engine.find(&args.name)?;
    engine.check_lead(&ws)?;
    let ws = engine.reassign(&ws, &args.to, args.lead.as_deref())?;
    done(
        args.json,
        json!({"name": ws.name, "owner": args.to}),
        format!("'{}' is now owned by '{}'", ws.name, args.to),
    );
    Ok(())
}

pub(super) fn cmd_claim(engine: &Engine, args: &ClaimArgs) -> Result<()> {
    let agent = engine
        .actor()
        .context("claim needs --agent <name> (or SHADOW_AGENT)")?;
    let role = args.role.as_str();
    let reviewer = role == "reviewer";
    let tags = tag_list(&args.tags)?;
    let only = args.name.as_ref().map(|n| engine.find(n)).transpose()?;
    let Some(ws) = engine.claim(reviewer, &tags, only.as_ref().map(|w| w.id))? else {
        if let Some(w) = only {
            anyhow::bail!(
                "'{}' cannot be claimed as {role} by {agent}: it must be a task open for that role \
                 and have every requested tag (see `shadow task {}`)",
                w.name,
                w.name
            );
        }
        if args.json {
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
        Some(conflicts::sync_clean(engine, &ws.name))
    };
    let (synced, needs_sync) = match catch_up {
        Some(Ok(CleanSync::Updated(files))) => (files, Vec::new()),
        Some(Ok(CleanSync::Conflicts(paths))) => (Vec::new(), paths),
        Some(Err(e)) => (Vec::new(), vec![format!("{e:#}")]),
        None => (Vec::new(), Vec::new()),
    };
    if args.json {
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
    if same(ws.owner.as_deref(), agent) {
        Some("owner")
    } else if same(ws.reviewer.as_deref(), agent) {
        Some("reviewer")
    } else {
        None
    }
}

pub(super) fn cmd_task(engine: &Engine, args: &TaskArgs) -> Result<()> {
    let agent = engine.actor();
    let Some(name) = &args.name else {
        let agent = agent.context("name a task, or give --agent <name> to list its tasks")?;
        let mine: Vec<(Workspace, &str)> = engine
            .list()?
            .into_iter()
            .filter(|w| w.status == WorkspaceStatus::Active)
            .filter_map(|w| role_of(&w, agent).map(|role| (w, role)))
            .collect();
        if args.json {
            let rows: Vec<_> = mine
                .iter()
                .map(|(w, role)| json!({"name": w.name, "state": w.state.map(TaskState::as_str), "role": role}))
                .collect();
            print_json(&rows)?;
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
    if args.json {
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
        print_json(&row)?;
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

/// Tag or untag a workspace. Its leader (or the chief) only.
pub(super) fn cmd_tag(engine: &Engine, args: &TagArgs) -> Result<()> {
    let ws = engine.find(&args.name)?;
    engine.check_lead(&ws)?;
    let add = tag_list(&args.add)?;
    let ws = engine.tag(&ws, &add, &args.remove)?;
    done(
        args.json,
        json!({"name": ws.name, "tags": ws.tags}),
        format!("'{}' tags: {}", ws.name, ws.tags.join(", ")),
    );
    Ok(())
}
