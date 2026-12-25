// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Following what happens: `events` and `wait`.

use super::*;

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

fn print_event(e: &Event) {
    let by =
        e.by.as_deref()
            .map_or(String::new(), |b| format!(" by {b}"));
    let text = match e.text.as_str() {
        "" => String::new(),
        text => format!(": {text}"),
    };
    println!(
        "#{:<5} {} {:<10} {}{by}{text}",
        e.seq,
        e.at.format("%Y-%m-%d %H:%M:%SZ"),
        e.kind,
        e.workspace
    );
}

/// Print the events after `since` (default: the last 20). With `follow`, keep printing.
///
/// `events.seq` says when there is a new one, so the database stays free in between.
pub(super) fn cmd_events(engine: Engine, args: &EventsArgs) -> Result<()> {
    let filter = &EventFilter {
        workspace: args.workspace.clone(),
        agent: engine.actor().map(String::from),
        leader: args.leader.clone(),
        tags: tag_list(&args.tags)?,
    };
    let json = args.json;
    let db_path = engine.db_path().to_path_buf();
    let mut seen = args.since.unwrap_or(0);
    drop(engine);
    // Without --since, the last 20 events that pass the filters.
    let mut first = args.since.is_none();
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
            println!("{}", json!({"gap": true, "oldest": oldest}));
        } else if let Some(oldest) = gap {
            println!("gap: events before #{oldest} were pruned");
        }
        for e in &wanted {
            if json {
                println!("{}", serde_json::to_string(e)?);
            } else {
                print_event(e);
            }
        }
        if !args.follow {
            return Ok(());
        }
        // Every 10th poll the database is read anyway, in case a publish failed.
        let mut polls = 0u32;
        while Db::published_seq(&db_path) == published {
            if args.exit_with.is_some_and(|pid| !alive(pid)) {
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

/// The workspaces `wait` watches: those named, or every active task with `tags`.
fn to_watch(engine: &Engine, names: &[String], tags: &[String]) -> Result<Vec<(Uuid, String)>> {
    if names.is_empty() {
        let mut tasks = engine.list()?;
        tasks.retain(|w| {
            w.status == WorkspaceStatus::Active && w.state.is_some() && selected(w, tags, None)
        });
        anyhow::ensure!(
            !tasks.is_empty(),
            "no workspace has a task state; start one with `shadow new <name> --task`"
        );
        return Ok(tasks.into_iter().map(|w| (w.id, w.name)).collect());
    }
    let mut found = Vec::new();
    for name in names {
        // A workspace merged before the wait started has finished too.
        let ws = match engine.find(name) {
            Ok(ws) => ws,
            Err(e) => engine.merged_record(name)?.ok_or(e)?,
        };
        found.push((ws.id, ws.name));
    }
    Ok(found)
}

/// Whether a task in `state` has got as far as `want`; approval also meets review.
fn reached(state: TaskState, want: TaskState) -> bool {
    state == want || (want == TaskState::Review && state == TaskState::Approved)
}

/// How a watched workspace ended, with its summary; none while it is still going.
fn end_state(
    ws: Option<&Workspace>,
    only: Option<TaskState>,
) -> Option<(&'static str, Option<String>)> {
    let Some(ws) = ws else {
        return Some(("gone", None));
    };
    if ws.status == WorkspaceStatus::Merged {
        return Some(("merged", None));
    }
    if !Path::new(&ws.path).exists() {
        return Some(("gone", None));
    }
    let state = ws.state.filter(|s| *s != TaskState::Working)?;
    only.is_none_or(|only| reached(state, only))
        .then(|| (state.as_str(), ws.summary.clone()))
}

/// Wait until the watched workspaces are in review, approved, failed, merged or gone.
///
/// Holds no database between polls, so other commands run meanwhile.
pub(super) fn cmd_wait(engine: Engine, args: &WaitArgs) -> Result<()> {
    let only = args.state.as_deref().and_then(|state| {
        [TaskState::Review, TaskState::Approved, TaskState::Failed]
            .into_iter()
            .find(|t| t.as_str() == state)
    });
    let json = args.json;
    let root = engine.root().to_path_buf();
    let watched = to_watch(&engine, &args.names, &tag_list(&args.tags)?)?;
    drop(engine);

    let start = Instant::now();
    let db_path = root.join(".shadow/metadata.redb");
    let mut published = None;
    let mut all = Vec::new();
    let mut polls = 0u32;
    loop {
        // Opened only after a change, or every 10th poll in case one was missed: waiting must
        // not lock out the others.
        let now = Db::published_seq(&db_path);
        if published != Some(now) || polls.is_multiple_of(10) {
            published = Some(now);
            all = Engine::open(&root)?.list()?;
        }
        polls += 1;
        let mut finished = Vec::new();
        let mut pending = Vec::new();
        for (id, name) in &watched {
            let ws = all.iter().find(|w| w.id == *id);
            match end_state(ws, only) {
                Some((state, summary)) => finished.push(json!({
                    "name": name,
                    "state": state,
                    "summary": summary,
                    "changed_files": ws.and_then(changed_files),
                })),
                None => pending.push(name.clone()),
            }
        }
        if !finished.is_empty() {
            if json {
                print_json(&finished)?;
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
        if args.timeout.is_some_and(|t| start.elapsed() >= t) {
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
