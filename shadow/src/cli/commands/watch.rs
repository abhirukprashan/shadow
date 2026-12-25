// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Following what happens: `events` and `wait`.

use super::*;

/// What `events` keeps: one workspace, one agent's view, a leader's tasks, some tags.
struct EventFilter {
    workspace: Option<String>,
    agent: Option<String>,
    leader: Option<String>,
    tags: Vec<String>,
}

impl EventFilter {
    /// An agent sees the events of tasks it owns or reviews, and its own.
    fn wants(&self, e: &Event, tasks: &[Workspace]) -> bool {
        let of_agent = |agent: &String| {
            let is = |name: &Option<String>| same(name.as_deref(), agent);
            let now = |t: &Workspace| t.name == e.workspace && (is(&t.owner) || is(&t.reviewer));
            is(&e.by) || is(&e.owner) || is(&e.reviewer) || tasks.iter().any(now)
        };
        let of_leader = |leader: &String| same(e.leader.as_deref(), leader);
        self.workspace.as_ref().is_none_or(|w| *w == e.workspace)
            && self.leader.as_ref().is_none_or(of_leader)
            && self.tags.iter().all(|t| e.tags.contains(t))
            && self.agent.as_ref().is_none_or(of_agent)
    }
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
pub(super) fn cmd_events(engine: Engine, args: &EventsArgs) -> Result<Reply> {
    let filter = EventFilter {
        workspace: args.workspace.clone(),
        agent: engine.actor().map(String::from),
        leader: args.leader.clone(),
        tags: tag_list(&args.tags)?,
    };
    let json = args.json;
    let db_path = engine.db_path().to_path_buf();
    let mut since = args.since;
    drop(engine);
    loop {
        // Read before the events, so an event written meanwhile is never missed.
        let published = Db::published_seq(&db_path);
        let db = Db::open(&db_path)?;
        let tasks = db.workspaces()?;
        let wants = |e: &Event| filter.wants(e, &tasks);
        let mut gap = None;
        let (newest, events) = match since {
            None => db.newest_events(20, wants)?,
            Some(seen) => {
                let mut events = db.events_after(seen)?;
                // Events older than the oldest kept one were pruned: say so.
                gap = events.first().map(|e| e.seq).filter(|&s| s > seen + 1);
                let newest = events.last().map_or(seen, |e| e.seq);
                events.retain(wants);
                (newest, events)
            }
        };
        since = Some(newest);
        drop(db);
        match gap {
            Some(oldest) if json => println!("{}", json!({"gap": true, "oldest": oldest})),
            Some(oldest) => println!("gap: events before #{oldest} were pruned"),
            None => {}
        }
        for e in &events {
            if json {
                println!("{}", serde_json::to_string(e)?);
            } else {
                print_event(e);
            }
        }
        if !args.follow {
            return Ok(Reply::default());
        }
        // After 10 polls the database is read anyway, in case a publish failed.
        for _ in 0..10 {
            if Db::published_seq(&db_path) != published {
                break;
            }
            if args.exit_with.is_some_and(|pid| !alive(pid)) {
                return Ok(Reply::default());
            }
            std::thread::sleep(Duration::from_secs(1));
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
pub(super) fn cmd_wait(engine: Engine, args: &WaitArgs) -> Result<Reply> {
    let only = [TaskState::Review, TaskState::Approved, TaskState::Failed]
        .into_iter()
        .find(|state| args.state.as_deref() == Some(state.as_str()));
    let watched = to_watch(&engine, &args.names, &tag_list(&args.tags)?)?;
    let (root, db_path) = (engine.root().to_path_buf(), engine.db_path().to_path_buf());
    drop(engine);

    let start = Instant::now();
    let (mut published, mut polls, mut all) = (0, 0u32, Vec::new());
    loop {
        // Opened only after a change, or every 10th poll in case one was missed: waiting must
        // not lock out the others.
        let now = Db::published_seq(&db_path);
        if published != now || polls.is_multiple_of(10) {
            published = now;
            all = Engine::open(&root)?.list()?;
        }
        polls += 1;
        let (mut rows, mut lines) = (Vec::new(), Vec::new());
        for (id, name) in &watched {
            let ws = all.iter().find(|w| w.id == *id);
            let Some((state, summary)) = end_state(ws, only) else {
                continue;
            };
            let about = summary.as_ref().map(|s| format!(" — {s}"));
            lines.push(format!("{name}: {state}{}", about.unwrap_or_default()));
            rows.push(json!({
                "name": name,
                "state": state,
                "summary": summary,
                "changed_files": ws.and_then(changed_files),
            }));
        }
        if !rows.is_empty() {
            return Reply::list(&rows, lines);
        }
        if args.timeout.is_some_and(|t| start.elapsed() >= t) {
            let names: Vec<&str> = watched.iter().map(|(_, name)| name.as_str()).collect();
            let still = format!("still working: {}", names.join(", "));
            give_up(&still, 124, args.json);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}
