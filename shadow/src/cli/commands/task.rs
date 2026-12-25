// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Tasks: making, claiming and moving them on.

use super::*;

pub(super) fn cmd_new(engine: &Engine, args: NewArgs) -> Result<Reply> {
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
    let lineage = describe_lineage(&engine.list().unwrap_or_default(), &ws);
    Ok(Reply::done(
        json!({"name": ws.name, "path": ws.path, "parent": parent, "owner": ws.owner, "description": ws.description}),
        format!(
            "created workspace '{}' ({lineage})\n  path: {}",
            ws.name, ws.path
        ),
    ))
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

pub(super) fn cmd_promote(engine: &Engine, ws: &Workspace, args: &PromoteArgs) -> Result<Reply> {
    let ws = engine.promote(ws, &args.message)?;
    let reply = step(&ws, &args.message);
    if args.json {
        return Ok(reply);
    }
    let changes = workspace_changes(Path::new(&ws.path))?;
    let files: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    let listed = match files.is_empty() {
        true => String::new(),
        false => format!(" ({})", files.join(", ")),
    };
    Ok(Reply {
        text: format!(
            "{} '{}' is in review: {} file(s){listed}; a reviewer takes it with `shadow claim --role reviewer`",
            "✓".green(),
            ws.name,
            files.len()
        ),
        ..reply
    })
}

pub(super) fn cmd_approve(engine: &Engine, args: &ApproveArgs) -> Result<Reply> {
    let ws = engine.approve(&engine.find(&args.name)?, &args.message)?;
    Ok(step(&ws, &args.message))
}

pub(super) fn cmd_demote(engine: &Engine, args: &DemoteArgs) -> Result<Reply> {
    let ws = engine.find(&args.name)?;
    if !same(ws.reviewer.as_deref(), engine.actor().unwrap_or_default()) {
        engine.check_lead(&ws)?;
    }
    let ws = engine.demote(&ws, &args.message)?;
    Ok(step(&ws, &args.message))
}

pub(super) fn cmd_fail(engine: &Engine, ws: &Workspace, args: &FailArgs) -> Result<Reply> {
    let ws = engine.fail(ws, &args.message)?;
    Ok(step(&ws, &args.message))
}

/// What a step on a task left it as.
fn step(ws: &Workspace, text: &str) -> Reply {
    let state = match ws.state {
        Some(TaskState::Review) => "in review",
        s => s.map_or("", TaskState::as_str),
    };
    Reply::done(
        json!({"name": ws.name, "state": ws.state, "message": text}),
        format!("'{}' is {state}: {text}", ws.name),
    )
}

pub(super) fn cmd_release(engine: &Engine, args: &ReleaseArgs) -> Result<Reply> {
    let ws = engine.release(&engine.find(&args.name)?, &args.message)?;
    Ok(Reply::done(
        json!({"name": ws.name, "state": ws.state, "message": args.message}),
        format!("released '{}': {}", ws.name, args.message),
    ))
}

pub(super) fn cmd_reassign(engine: &Engine, args: &ReassignArgs) -> Result<Reply> {
    let ws = engine.find(&args.name)?;
    engine.check_lead(&ws)?;
    let ws = engine.reassign(&ws, &args.to, args.lead.as_deref())?;
    Ok(Reply::done(
        json!({"name": ws.name, "owner": args.to}),
        format!("'{}' is now owned by '{}'", ws.name, args.to),
    ))
}

pub(super) fn cmd_claim(engine: &Engine, args: &ClaimArgs) -> Result<Reply> {
    let agent = engine
        .actor()
        .context("claim needs --agent <name> (or SHADOW_AGENT)")?;
    let role = args.role.as_str();
    let reviewer = args.role == Seat::Reviewer;
    let tags = tag_list(&args.tags)?;
    let only = args.name.as_ref().map(|n| engine.find(n)).transpose()?;
    let Some(ws) = engine.claim(args.role, &tags, only.as_ref().map(|w| w.id))? else {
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
    let (synced, needs_sync) = match reviewer {
        true => Default::default(),
        false => match conflicts::sync_clean(engine, &ws.name) {
            Ok(CleanSync::Updated(files)) => (files, Vec::new()),
            Ok(CleanSync::Conflicts(paths)) => (Vec::new(), paths),
            Err(e) => (Vec::new(), vec![format!("{e:#}")]),
        },
    };

    let mut lines = vec![format!("claimed '{}' as {role}", ws.name)];
    lines.push(match &review {
        Some(name) => format!("  review copy: {name} ({path})"),
        None => format!("  path: {path}"),
    });
    if let Some(brief) = &ws.brief {
        lines.push(format!("  brief: {brief}"));
    }
    if review.is_none() {
        lines.push(format!(
            "  note: git does not work in a workspace on purpose; use `shadow diff {}`. \
             Never edit or commit .shadow-baseline*, .shadow-artifacts or .shadow-lock: Shadow's own.",
            ws.name
        ));
    }
    if !synced.is_empty() {
        lines.push(format!(
            "  brought in {} change(s) from the project: {}",
            synced.len(),
            synced.join(", ")
        ));
    }
    if !needs_sync.is_empty() {
        lines.push(format!(
            "  conflicts with the project (run `shadow sync {}`): {}",
            ws.name,
            needs_sync.join(", ")
        ));
    }
    Ok(Reply::done(
        json!({"name": ws.name, "role": role, "path": path, "review": review, "brief": ws.brief, "synced": synced, "needs_sync": needs_sync}),
        lines.join("\n"),
    ))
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

/// The tasks that `agent` owns or reviews.
fn tasks_of(engine: &Engine, agent: &str) -> Result<Reply> {
    let (mut rows, mut lines) = (Vec::new(), Vec::new());
    for ws in engine.list()? {
        if ws.status != WorkspaceStatus::Active {
            continue;
        }
        if let Some(role) = role_of(&ws, agent) {
            rows.push(json!({"name": ws.name, "state": ws.state, "role": role}));
            let state = ws.state.map_or("no task", TaskState::as_str);
            lines.push(format!("{}: {role}, {state}", ws.name));
        }
    }
    Reply::list(&rows, lines)
}

pub(super) fn cmd_task(engine: &Engine, args: &TaskArgs) -> Result<Reply> {
    let agent = engine.actor();
    let Some(name) = &args.name else {
        let agent = agent.context("name a task, or give --agent <name> to list its tasks")?;
        return tasks_of(engine, agent);
    };
    let ws = engine.find(name)?;
    let state = ws.state.map_or("no task", TaskState::as_str);
    let tags = Some(ws.tags.join(", ")).filter(|tags| !tags.is_empty());
    let mut lines = vec![format!("{} [{state}]", ws.name.bold())];
    for (label, value) in [
        ("owner", &ws.owner),
        ("reviewer", &ws.reviewer),
        ("lead", &ws.leader),
        ("tags", &tags),
        ("brief", &ws.brief),
    ] {
        lines.extend(value.as_ref().map(|value| format!("  {label}: {value}")));
    }
    for note in &ws.notes {
        let by = note.by.as_deref().unwrap_or("leader");
        lines.push(format!("  {by}: {} {}", note.action, note.text));
    }
    let row = json!({
        "name": ws.name,
        "state": ws.state,
        "owner": ws.owner,
        "reviewer": ws.reviewer,
        "approvals": ws.approvals,
        "reviews": ws.reviews_needed(),
        "brief": ws.brief,
        "notes": ws.notes,
        "role": agent.and_then(|a| role_of(&ws, a)),
        "leader": ws.leader,
        "tags": ws.tags,
    });
    Reply::list(&row, lines)
}

/// Tag or untag a workspace. Its leader (or the chief) only.
pub(super) fn cmd_tag(engine: &Engine, args: &TagArgs) -> Result<Reply> {
    let ws = engine.find(&args.name)?;
    engine.check_lead(&ws)?;
    let add = tag_list(&args.add)?;
    let ws = engine.tag(&ws, &add, &args.remove)?;
    Ok(Reply::done(
        json!({"name": ws.name, "tags": ws.tags}),
        format!("'{}' tags: {}", ws.name, ws.tags.join(", ")),
    ))
}
