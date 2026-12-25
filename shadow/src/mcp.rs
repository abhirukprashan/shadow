// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! `shadow mcp`: an MCP server on stdio. Each tool runs the shadow CLI with `--json`,
//! so the server never holds the project database.

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::cli::app::parse_duration;
use crate::engine::workspace::{agent_name, review_copy_name};
use crate::utils::process::kill_tree;

const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const READ_LIMIT: u64 = 200 * 1024;
const MAX_LINE: u64 = 4 * 1024 * 1024;
const CAP: usize = 30 * 1024;
/// exec and wait stop their own work at their timeout and reply; this is only a backstop.
const TOOL_GRACE: Duration = Duration::from_secs(15);
const LEAD: &[&str] = &[
    "new",
    "new_tasks",
    "status",
    "task",
    "wait",
    "diff",
    "merge",
    "conflicts",
    "resolve",
    "sync",
    "sync_all",
    "demote",
    "reassign",
    "drop",
    "undo",
    "revert",
    "events",
];
const WORKER: &[&str] = &[
    "claim", "next", "switch", "task", "exec", "diff", "commit", "restore", "sync", "promote",
    "fail", "release",
];
const REVIEWER: &[&str] = &[
    "claim", "next", "task", "diff", "read", "exec", "approve", "demote", "release",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Chief,
    Lead,
    Worker,
    Reviewer,
}

/// The session's identity, fixed at start; every CLI call carries it.
#[derive(Clone)]
struct Who {
    role: Role,
    agent: String,
    tags: Vec<String>,
    exe: PathBuf,
    root: PathBuf,
    kids: Arc<Mutex<Kids>>,
}

/// The CLI children running now, shared by all copies of `Who`.
#[derive(Default)]
struct Kids {
    pids: Vec<u32>,
    /// The stop flag of the running call: once set, no new child starts.
    running: Option<Arc<AtomicBool>>,
    /// The server stops: no call may start a child any more.
    closing: bool,
}

struct Run {
    ok: bool,
    stdout: String,
    text: String,
}

type Reply = Result<(String, bool), String>;

impl Who {
    /// The start of every call: the subcommand, `--json` and the caller's name.
    fn args(&self, sub: &str) -> Vec<String> {
        let mut v = vec![
            sub.to_string(),
            "--json".into(),
            "--agent".into(),
            self.agent.clone(),
        ];
        if self.role == Role::Chief {
            v.push("--chief".into());
        }
        v
    }

    fn kids(&self) -> std::sync::MutexGuard<'_, Kids> {
        self.kids.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a new call: its children may run only while `stop` is not set.
    fn begin(&self, stop: Arc<AtomicBool>) {
        self.kids().running = Some(stop);
    }

    fn run(&self, args: &[String]) -> Run {
        let spawned = {
            let mut k = self.kids();
            if k.closing || k.running.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                return Run {
                    ok: false,
                    stdout: String::new(),
                    text: "not run: the call timed out or the server is stopping".into(),
                };
            }
            let mut cmd = Command::new(&self.exe);
            cmd.args(args)
                .current_dir(&self.root)
                .env_remove("SHADOW_CHIEF")
                .env_remove("SHADOW_AGENT")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // Own group, so a kill of the group also stops what the child started.
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            let c = cmd.spawn();
            if let Ok(c) = &c {
                k.pids.push(c.id());
            }
            c
        };
        let out = spawned.and_then(|c| {
            let pid = c.id();
            let out = c.wait_with_output();
            self.kids().pids.retain(|p| *p != pid);
            out
        });
        match out {
            Ok(o) => {
                let stdout = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
                let stderr = String::from_utf8_lossy(&o.stderr).trim_end().to_string();
                let ok = o.status.success();
                let text = if ok || stderr.is_empty() {
                    stdout.clone()
                } else {
                    format!("{stdout}\n{stderr}")
                };
                Run { ok, stdout, text }
            }
            Err(e) => Run {
                ok: false,
                stdout: String::new(),
                text: format!("could not run shadow: {e}"),
            },
        }
    }
}

/// A message tool: `--message` goes before `--` and the workspace, so no value reads as a flag.
fn message(w: &Who, sub: &str, msg: String, ws: &str) -> Run {
    let mut v = w.args(sub);
    v.push(format!("--message={msg}"));
    w.run(&with(v, ws))
}

/// Adds user values after `--`, so they are never read as flags (none adds nothing).
fn pos(mut v: Vec<String>, xs: Vec<String>) -> Vec<String> {
    if !xs.is_empty() {
        v.push("--".into());
        v.extend(xs);
    }
    v
}

fn with(v: Vec<String>, x: &str) -> Vec<String> {
    pos(v, vec![x.to_string()])
}

fn plain(v: &str, k: &str) -> Result<(), String> {
    if v.starts_with('-') {
        return Err(format!(
            "'{v}' is not a valid {k}: it cannot start with '-'"
        ));
    }
    Ok(())
}

fn parsed(r: &Run) -> Value {
    serde_json::from_str(&r.stdout).unwrap_or(Value::Null)
}

fn done(r: Run) -> Reply {
    Ok((cap(r.text, false), !r.ok))
}

/// `sync`, naming the next step when it leaves conflicts (the CLI says it only without `--json`).
fn synced(w: &Who, ws: &str) -> Reply {
    let mut r = w.run(&with(w.args("sync"), ws));
    let left = parsed(&r)["conflicts"]
        .as_array()
        .is_some_and(|c| !c.is_empty());
    if left {
        let task = parsed(&w.run(&with(w.args("task"), ws)));
        r.text += match (w.role, task["state"].is_null()) {
            (Role::Worker, _) => "\nremove the conflict markers in those files, then promote",
            (_, true) => "\nresolve them (resolve tool), then merge",
            (_, false) => {
                "\nresolve them (resolve tool, take edited|workspace|project), then promote"
            }
        };
    }
    done(r)
}

fn opt<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k)?.as_str().filter(|s| !s.is_empty())
}

fn need<'a>(a: &'a Value, k: &str) -> Result<&'a str, String> {
    opt(a, k).ok_or_else(|| format!("missing argument '{k}': pass it and call again"))
}

fn list(a: &Value, k: &str) -> Result<Vec<String>, String> {
    let Some(v) = a.get(k).filter(|v| !v.is_null()) else {
        return Ok(vec![]);
    };
    let bad = || format!("'{k}' must be a list of strings");
    v.as_array()
        .ok_or_else(bad)?
        .iter()
        .map(|x| x.as_str().map(String::from).ok_or_else(bad))
        .collect()
}

fn arg<'a>(a: &'a Value, k: &str) -> Result<&'a str, String> {
    let v = need(a, k)?;
    plain(v, k)?;
    Ok(v)
}

fn lists(a: &Value, k: &str) -> Result<Vec<String>, String> {
    let v = list(a, k)?;
    for x in &v {
        plain(x, k)?;
    }
    Ok(v)
}

fn on(a: &Value, k: &str) -> bool {
    a.get(k).and_then(Value::as_bool).unwrap_or(false)
}

/// The CLI's text diff for a task, cut to the paths that start with `path`.
fn diff_text(w: &Who, ws: &str, path: Option<&str>) -> Reply {
    let mut v = w.args("diff");
    v.retain(|x| x != "--json");
    if let Some(p) = path {
        v.push(format!("--path={p}"));
    }
    let r = w.run(&with(v, ws));
    if !r.ok {
        return done(r);
    }
    Ok((cap(r.stdout, false), false))
}

/// Cuts `s` to about CAP bytes: the head only, or the head and the tail.
fn cap(s: String, keep_tail: bool) -> String {
    if s.len() <= CAP {
        return s;
    }
    if !keep_tail {
        let mut h = CAP;
        while !s.is_char_boundary(h) {
            h -= 1;
        }
        return format!("{}\n...truncated, {} more bytes", &s[..h], s.len() - h);
    }
    let (mut h, mut t) = (CAP / 2, s.len() - CAP / 2);
    while !s.is_char_boundary(h) {
        h -= 1;
    }
    while !s.is_char_boundary(t) {
        t += 1;
    }
    format!(
        "{}\n...truncated, {} more bytes\n{}",
        &s[..h],
        t - h,
        &s[t..]
    )
}

fn changed_list(r: &Run) -> String {
    parsed(r)
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|x| {
                    format!(
                        "{} {}",
                        x["change"].as_str().unwrap_or("?"),
                        x["path"].as_str().unwrap_or("?")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn notes_text(notes: &Value) -> String {
    let rows: Vec<String> = notes
        .as_array()
        .map(|v| v.iter().map(Value::to_string).collect())
        .unwrap_or_default();
    if rows.is_empty() {
        "notes: none\n".into()
    } else {
        format!("notes:\n  {}\n", rows.join("\n  "))
    }
}

fn names(role: Role) -> impl Iterator<Item = &'static str> {
    let base: &'static [&'static str] = match role {
        Role::Lead | Role::Chief => LEAD,
        Role::Worker => WORKER,
        Role::Reviewer => REVIEWER,
    };
    let extra: &'static [&'static str] = if role == Role::Chief {
        &["assign_lead"]
    } else {
        &[]
    };
    base.iter().chain(extra).copied()
}

/// The tool definition for `role`; the same name can mean other arguments per role.
fn def(role: Role, name: &str) -> Value {
    let s = |d: &str| json!({"type": "string", "description": d});
    let i = |d: &str| json!({"type": "integer", "description": d});
    let b = |d: &str| json!({"type": "boolean", "description": d});
    let l = |d: &str| json!({"type": "array", "items": {"type": "string"}, "description": d});
    let ws = || s("Workspace (task) name.");
    let (desc, props, req): (&str, Vec<(&str, Value)>, Vec<&str>) = match (role, name) {
        (Role::Lead | Role::Chief, "new") => (
            "Create a task for an agent (the default) or a plain workspace (task=false). Call to start work.",
            vec![
                ("name", s("Task name.")),
                ("brief", s("What the task is for.")),
                ("owner", s("Agent that works on it.")),
                ("reviews", i("Approvals needed before merge (default 1).")),
                ("task", b("false for a plain workspace.")),
                ("tags", l("Tags that claim and status select by.")),
            ],
            vec!["name"],
        ),
        (Role::Lead | Role::Chief, "new_tasks") => (
            "Create several tasks in one call; stops at the first that fails and says which were made.",
            vec![(
                "tasks",
                json!({"type": "array", "items": {"type": "object"}, "description": "Each {name, brief?, owner?, reviews?, tags?: [string]}."}),
            )],
            vec!["tasks"],
        ),
        (Role::Lead | Role::Chief, "status") => (
            "List workspaces and their states. Call to see what is running.",
            vec![("full", b("Also each brief and its notes."))],
            vec![],
        ),
        (Role::Lead | Role::Chief, "task") => (
            "Show one task's brief, state, owner and notes.",
            vec![("workspace", ws())],
            vec!["workspace"],
        ),
        (Role::Lead | Role::Chief, "wait") => (
            "Wait until tasks are in review, approved or failed. Call after new_tasks to block on results.",
            vec![
                ("workspaces", l("Names; none means every active task.")),
                (
                    "state",
                    json!({"type": "string", "enum": ["review", "approved", "failed"]}),
                ),
                ("timeout", s("Like 90, 5m or 2h (default 5m).")),
            ],
            vec![],
        ),
        (Role::Lead | Role::Chief, "diff") => (
            "Show the files a task changed. Call before merge to review it.",
            vec![
                ("workspace", ws()),
                ("path", s("Only paths starting with this.")),
            ],
            vec!["workspace"],
        ),
        (Role::Lead | Role::Chief, "merge") => (
            "Merge approved tasks into the project. Call with approved=true, or workspaces; use dry_run first if unsure.",
            vec![
                ("workspaces", l("Workspaces, merged in order.")),
                (
                    "approved",
                    b("Merge every approved task, first come first served."),
                ),
                ("continue", b("Go on after a conflict stopped a queue.")),
                ("abort", b("Forget the pending conflicts of a merge.")),
                ("dry_run", b("Show what would change; change nothing.")),
                ("force", b("Merge a task still marked working.")),
                (
                    "check",
                    s("Shell command run on the merged result first; a failure merges nothing."),
                ),
            ],
            vec![],
        ),
        (Role::Lead | Role::Chief, "conflicts") => (
            "List the conflicts of pending merges.",
            vec![("workspace", ws())],
            vec![],
        ),
        (Role::Lead | Role::Chief, "resolve") => (
            "Take one side's whole file, or your hand edit, for a conflict; then merge again.",
            vec![
                ("workspace", ws()),
                ("path", s("The conflicted path.")),
                (
                    "take",
                    s(
                        "'project', the source workspace name, or 'edited' to keep a hand-resolved file.",
                    ),
                ),
            ],
            vec!["workspace", "path", "take"],
        ),
        (Role::Lead | Role::Chief, "sync") => (
            "Bring the project's changes into a workspace; use when a merge left it behind.",
            vec![("workspace", ws())],
            vec!["workspace"],
        ),
        (Role::Lead | Role::Chief, "sync_all") => (
            "Sync every idle task that has no conflicts.",
            vec![],
            vec![],
        ),
        (Role::Lead | Role::Chief, "demote") => (
            "Send a task in review back to work with findings.",
            vec![("workspace", ws()), ("findings", s("What must change."))],
            vec!["workspace", "findings"],
        ),
        (Role::Lead | Role::Chief, "reassign") => (
            "Give a task to another agent.",
            vec![("workspace", ws()), ("agent", s("The new owner."))],
            vec!["workspace", "agent"],
        ),
        (Role::Lead | Role::Chief, "drop") => (
            "Remove a workspace without merging it.",
            vec![("workspace", ws())],
            vec!["workspace"],
        ),
        (Role::Lead | Role::Chief, "undo") => {
            ("Roll back the latest operation of anyone.", vec![], vec![])
        }
        (Role::Lead | Role::Chief, "revert") => (
            "Take the latest merge of a workspace back with a new merge.",
            vec![("workspace", ws())],
            vec!["workspace"],
        ),
        (Role::Lead | Role::Chief, "events") => (
            "List events after a number (seq), in JSON Lines.",
            vec![("since", i("Only events after this seq."))],
            vec![],
        ),
        (Role::Chief, "assign_lead") => (
            "Hand a task to a leader too (the chief only).",
            vec![("workspace", ws()), ("lead", s("The leader's name."))],
            vec!["workspace", "lead"],
        ),
        (Role::Worker, "claim") | (Role::Reviewer, "claim") => (
            "Claim the next task waiting for you, or the one named. Call first; then edit files in the path it returns.",
            vec![("workspace", s("Claim exactly this task."))],
            vec![],
        ),
        (Role::Worker, "next") | (Role::Reviewer, "next") => (
            "Return your current task with its notes, or claim one if you have none.",
            vec![],
            vec![],
        ),
        (Role::Worker, "switch") => (
            "Make one of your own tasks current, and sync it with the project.",
            vec![("workspace", ws())],
            vec!["workspace"],
        ),
        (Role::Worker, "task") | (Role::Reviewer, "task") => (
            "Show your current task's brief, state and notes.",
            vec![],
            vec![],
        ),
        (Role::Worker, "diff") => ("Show the files you changed.", vec![], vec![]),
        (Role::Reviewer, "diff") => (
            "Show the files the task changed; the path filter shows one file.",
            vec![("path", s("Only paths starting with this."))],
            vec![],
        ),
        (Role::Worker, "exec") | (Role::Reviewer, "exec") => (
            "Run a command in your workspace (or review copy) and get its output. Call to test.",
            vec![
                ("command", l("The program and its arguments.")),
                ("timeout", s("Like 90, 5m or 2h (default 10m).")),
            ],
            vec!["command"],
        ),
        (Role::Worker, "commit") => (
            "Save a checkpoint of your workspace.",
            vec![("message", s("What the checkpoint holds."))],
            vec!["message"],
        ),
        (Role::Worker, "restore") => (
            "Put your files back to a checkpoint.",
            vec![("checkpoint", s("Checkpoint id from the commit."))],
            vec!["checkpoint"],
        ),
        (Role::Worker, "sync") => (
            "Bring the project's changes into your workspace; call at a safe point.",
            vec![],
            vec![],
        ),
        (Role::Worker, "promote") => (
            "Call after you have edited and tested; freezes the task for review.",
            vec![("summary", s("One-line summary of the change."))],
            vec!["summary"],
        ),
        (Role::Worker, "fail") => (
            "Mark your task as failed, with the reason.",
            vec![("reason", s("Why it cannot be done."))],
            vec!["reason"],
        ),
        (Role::Worker, "release") | (Role::Reviewer, "release") => (
            "Give your current task back to the queue.",
            vec![("note", s("Why."))],
            vec!["note"],
        ),
        (Role::Reviewer, "read") => (
            "Read a file of the task's workspace (up to 200 KB).",
            vec![("path", s("Path relative to the workspace."))],
            vec!["path"],
        ),
        (Role::Reviewer, "approve") => (
            "Approve the task after you tested it in your copy.",
            vec![("notes", s("What you checked."))],
            vec!["notes"],
        ),
        (Role::Reviewer, "demote") => (
            "Send the task back to work with your findings.",
            vec![("findings", s("What must change."))],
            vec!["findings"],
        ),
        _ => ("", vec![], vec![]),
    };
    let props: serde_json::Map<String, Value> =
        props.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    json!({
        "name": name,
        "description": desc,
        "inputSchema": {"type": "object", "properties": props, "required": req},
    })
}

struct Session {
    who: Who,
    /// The workspace this session works in: the task for a reviewer.
    current: Option<String>,
}

impl Session {
    fn call(&mut self, name: &str, a: &Value) -> (String, bool) {
        if !names(self.who.role).any(|n| n == name) {
            return (format!("no tool '{name}' for this role"), true);
        }
        let (text, err) = match self.dispatch(name, a) {
            Ok(r) => r,
            Err(e) => (e, true),
        };
        if err {
            return (text, true);
        }
        let next = hint(name);
        let line = if next.is_empty() {
            format!("{name} ok")
        } else {
            format!("{name} ok; next: {next}")
        };
        (format!("{line}\n{text}"), false)
    }

    fn dispatch(&mut self, name: &str, a: &Value) -> Reply {
        match self.who.role {
            Role::Chief | Role::Lead => self.lead(name, a),
            Role::Worker => self.worker(name, a),
            Role::Reviewer => self.reviewer(name, a),
        }
    }

    fn cur(&self) -> Result<String, String> {
        self.current
            .clone()
            .ok_or_else(|| "claim or switch to a workspace first".to_string())
    }

    fn lead(&self, name: &str, a: &Value) -> Reply {
        let w = &self.who;
        match name {
            "new" => done(w.run(&new_args(w, a)?)),
            "new_tasks" => {
                let mut made = Vec::new();
                let tasks = a.get("tasks").and_then(Value::as_array).ok_or(
                    "missing argument 'tasks': pass an array of {name, brief, owner, reviews, tags}",
                )?;
                // Argument types are checked first; the CLI checks names and tags as it goes.
                let argv = tasks
                    .iter()
                    .map(|t| new_args(w, t))
                    .collect::<Result<Vec<_>, _>>()?;
                for (t, v) in tasks.iter().zip(&argv) {
                    let r = w.run(v);
                    if !r.ok {
                        let text = format!(
                            "stopped at '{}': {}\nmade: {}",
                            opt(t, "name").unwrap_or("?"),
                            r.text,
                            made.join(", ")
                        );
                        return Ok((text, true));
                    }
                    made.push(opt(t, "name").unwrap_or("?").to_string());
                }
                Ok((format!("made {}: {}", made.len(), made.join(", ")), false))
            }
            "status" => {
                let mut v = w.args("status");
                if on(a, "full") {
                    v.push("--full".into());
                }
                done(w.run(&v))
            }
            "task" => done(w.run(&with(w.args("task"), arg(a, "workspace")?))),
            "wait" => {
                let mut v = w.args("wait");
                v.push(format!("--timeout={}", opt(a, "timeout").unwrap_or("5m")));
                if let Some(s) = opt(a, "state") {
                    v.push(format!("--state={s}"));
                }
                done(w.run(&pos(v, lists(a, "workspaces")?)))
            }
            "diff" => diff_text(w, arg(a, "workspace")?, opt(a, "path")),
            "merge" => {
                let mut v = w.args("merge");
                for (key, flag) in [
                    ("approved", "--approved"),
                    ("continue", "--continue"),
                    ("abort", "--abort"),
                    ("dry_run", "--dry-run"),
                    ("force", "--force"),
                ] {
                    if on(a, key) {
                        v.push(flag.into());
                    }
                }
                if let Some(c) = opt(a, "check") {
                    v.push(format!("--check={c}"));
                }
                let mut r = w.run(&pos(v, lists(a, "workspaces")?));
                if !r.ok && r.text.contains("merge --continue") {
                    r.text += "\n(here: merge with continue=true or abort=true)";
                }
                done(r)
            }
            "conflicts" => {
                let mut v = w.args("conflicts");
                if let Some(ws) = opt(a, "workspace") {
                    plain(ws, "workspace")?;
                    v = with(v, ws);
                }
                done(w.run(&v))
            }
            "resolve" => {
                let mut v = w.args("resolve");
                v.push(format!("--take={}", arg(a, "take")?));
                let mut v = with(v, arg(a, "workspace")?);
                v.push(need(a, "path")?.into());
                done(w.run(&v))
            }
            "sync" => synced(w, arg(a, "workspace")?),
            "sync_all" => {
                let mut v = w.args("sync");
                v.push("--all".into());
                done(w.run(&v))
            }
            "demote" => done(message(
                w,
                "demote",
                need(a, "findings")?.into(),
                arg(a, "workspace")?,
            )),
            "reassign" => {
                let mut v = with(w.args("reassign"), arg(a, "workspace")?);
                v.push(arg(a, "agent")?.into());
                done(w.run(&v))
            }
            "drop" => done(w.run(&with(w.args("drop"), arg(a, "workspace")?))),
            "undo" => done(w.run(&w.args("undo"))),
            "revert" => done(w.run(&with(w.args("revert"), arg(a, "workspace")?))),
            "events" => {
                let since = a.get("since").and_then(Value::as_u64);
                done(w.run(&events_args(w, since)))
            }
            "assign_lead" => {
                // Keeps the owner; the lead flag adds the leader.
                let ws = arg(a, "workspace")?;
                let task = parsed(&w.run(&with(w.args("task"), ws)));
                let owner = task["owner"]
                    .as_str()
                    .ok_or("the task has no owner: reassign it to an agent first")?;
                let mut v = w.args("reassign");
                v.push(format!("--lead={}", arg(a, "lead")?));
                let mut v = with(v, ws);
                v.push(owner.into());
                done(w.run(&v))
            }
            _ => Err(format!("no tool '{name}' for this role")),
        }
    }

    fn worker(&mut self, name: &str, a: &Value) -> Reply {
        match name {
            "claim" => self.claim("worker", a),
            "next" => self.next("worker"),
            "switch" => {
                let ws = arg(a, "workspace")?.to_string();
                let w = &self.who;
                let mine = parsed(&w.run(&w.args("task")));
                let owned = mine
                    .as_array()
                    .is_some_and(|v| v.iter().any(|x| x["name"].as_str() == Some(ws.as_str())));
                if !owned {
                    return Err(format!(
                        "'{ws}' is not your task: claim one first, or switch to one listed by task"
                    ));
                }
                let mut v = w.args("sync");
                v.push("--clean-only".into());
                let v = with(v, &ws);
                let sync = w.run(&v);
                self.current = Some(ws.clone());
                Ok((format!("switched to {ws}\n{}", sync.text), !sync.ok))
            }
            "task" => done(self.who.run(&with(self.who.args("task"), &self.cur()?))),
            "exec" => self.exec(&self.cur()?, a),
            "diff" => done(self.who.run(&with(self.who.args("diff"), &self.cur()?))),
            "commit" => {
                let mut v = self.who.args("commit");
                v.push(format!("--message={}", need(a, "message")?));
                done(self.who.run(&with(v, &self.cur()?)))
            }
            "restore" => done(
                self.who
                    .run(&with(self.who.args("restore"), arg(a, "checkpoint")?)),
            ),
            "sync" => synced(&self.who, &self.cur()?),
            "promote" => {
                let r = message(
                    &self.who,
                    "promote",
                    need(a, "summary")?.into(),
                    &self.cur()?,
                );
                self.finish(r)
            }
            "fail" => {
                let r = message(&self.who, "fail", need(a, "reason")?.into(), &self.cur()?);
                self.finish(r)
            }
            "release" => self.release(a),
            _ => Err(format!("no tool '{name}' for this role")),
        }
    }

    fn reviewer(&mut self, name: &str, a: &Value) -> Reply {
        match name {
            "claim" => self.claim("reviewer", a),
            "next" => self.next("reviewer"),
            "task" => done(self.who.run(&with(self.who.args("task"), &self.cur()?))),
            "diff" => diff_text(&self.who, &self.cur()?, opt(a, "path")),
            "read" => {
                let rel = need(a, "path")?;
                let w = &self.who;
                let task = self.cur()?;
                let p = parsed(&w.run(&with(w.args("path"), &task)));
                let root = p["path"]
                    .as_str()
                    .ok_or("cannot find the task's workspace: check it with task")?;
                if !Path::new(rel)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                {
                    return Err(
                        "path must be relative and stay inside the workspace: use a path from diff"
                            .into(),
                    );
                }
                let full = Path::new(root).join(rel);
                let mut at = PathBuf::from(root);
                for c in Path::new(rel).components() {
                    at.push(c);
                    if fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
                        return Err(format!("{rel} passes through a link: links are not read"));
                    }
                }
                let real = fs::canonicalize(&full)
                    .map_err(|e| format!("{rel}: {e}; check the name with diff"))?;
                if !real.starts_with(fs::canonicalize(root).map_err(|e| e.to_string())?) {
                    return Err(format!("{rel} leaves the workspace"));
                }
                let len = fs::metadata(&full)
                    .map_err(|e| format!("{rel}: {e}; check the name with diff"))?
                    .len();
                if len > READ_LIMIT {
                    return Err(format!(
                        "{rel} is {len} bytes, over the 200 KB read limit: exec a command to read part of it"
                    ));
                }
                let bytes = fs::read(&full).map_err(|e| format!("{rel}: {e}"))?;
                Ok((String::from_utf8_lossy(&bytes).into_owned(), false))
            }
            "exec" => {
                let copy = review_copy_name(&self.cur()?, &self.who.agent);
                self.exec(&copy, a)
            }
            "approve" => {
                let r = message(&self.who, "approve", need(a, "notes")?.into(), &self.cur()?);
                self.finish(r)
            }
            "demote" => {
                let r = message(
                    &self.who,
                    "demote",
                    need(a, "findings")?.into(),
                    &self.cur()?,
                );
                self.finish(r)
            }
            "release" => self.release(a),
            _ => Err(format!("no tool '{name}' for this role")),
        }
    }

    fn exec(&self, ws: &str, a: &Value) -> Reply {
        let cmd = list(a, "command")?;
        if cmd.is_empty() {
            return Err(
                "missing argument 'command': pass it as an array, e.g. [\"cargo\", \"test\"]"
                    .into(),
            );
        }
        let mut v = self.who.args("exec");
        v.push(format!("--timeout={}", opt(a, "timeout").unwrap_or("10m")));
        v.push(format!("--exit-with={}", std::process::id()));
        v.push(ws.into());
        v.push("--".into());
        v.extend(cmd);
        let r = self.who.run(&v);
        Ok((cap(r.text, true), !r.ok))
    }

    /// Gives the current task back to the queue; worker and reviewer alike.
    fn release(&mut self, a: &Value) -> Reply {
        let r = message(&self.who, "release", need(a, "note")?.into(), &self.cur()?);
        self.finish(r)
    }

    /// A step that ends the hold on the current task (release, promote, fail, approve, demote).
    fn finish(&mut self, r: Run) -> Reply {
        if r.ok {
            self.current = None;
        }
        done(r)
    }

    /// Claims a task for `role` and says what it holds, in one result.
    fn claim(&mut self, role: &str, a: &Value) -> Reply {
        // A misspelled argument must not fall back to "any task".
        let mut keys = a.as_object().into_iter().flat_map(|o| o.keys());
        if let Some(k) = keys.find(|k| !["workspace", "timeout"].contains(&k.as_str())) {
            return Err(format!("unknown argument '{k}': claim takes 'workspace'"));
        }
        if a.get("workspace")
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            return Err("'workspace' must be a string".into());
        }
        let w = &self.who;
        let mut v = w.args("claim");
        v.push("--role".into());
        v.push(role.into());
        for t in &w.tags {
            v.push(format!("--tag={t}"));
        }
        if opt(a, "workspace").is_some() {
            v = with(v, arg(a, "workspace")?);
        }
        let r = w.run(&v);
        if !r.ok {
            return done(r);
        }
        let j = parsed(&r);
        let name = j["name"].as_str().unwrap_or_default().to_string();
        let task = parsed(&w.run(&with(w.args("task"), &name)));
        let mut text = format!(
            "claimed {name} ({role})\npath: {}\nbrief: {}\ncatch-up: {} synced, {} need sync\n",
            j["path"].as_str().unwrap_or("-"),
            j["brief"].as_str().unwrap_or("-"),
            j["synced"].as_array().map_or(0, Vec::len),
            j["needs_sync"].as_array().map_or(0, Vec::len),
        );
        if role == "reviewer" {
            let d = w.run(&with(w.args("diff"), &name));
            text.push_str(&format!("changed: {}\n", changed_list(&d)));
        }
        text.push_str(&notes_text(&task["notes"]));
        self.current = Some(name);
        Ok((text, false))
    }

    /// The current task with its notes, or a claim when there is none.
    fn next(&mut self, role: &str) -> Reply {
        if self.current.is_none() {
            // After a restart the session forgot its task: resume the one this agent holds.
            let (cli_role, state) = if role == "reviewer" {
                ("reviewer", "review")
            } else {
                ("owner", "working")
            };
            let mine = parsed(&self.who.run(&self.who.args("task")));
            let held = mine.as_array().and_then(|v| {
                v.iter().find(|x| {
                    x["role"].as_str() == Some(cli_role) && x["state"].as_str() == Some(state)
                })
            });
            self.current = held.and_then(|x| x["name"].as_str()).map(String::from);
        }
        match self.current.clone() {
            Some(cur) => {
                let r = self.who.run(&with(self.who.args("task"), &cur));
                if !r.ok {
                    return done(r);
                }
                let text = format!("current {cur}\n{}", notes_text(&parsed(&r)["notes"]));
                Ok((text, false))
            }
            None => self.claim(role, &Value::Null),
        }
    }
}

/// The CLI arguments for one `new` call (a tool call or one of `new_tasks`).
fn new_args(w: &Who, t: &Value) -> Result<Vec<String>, String> {
    let n = arg(t, "name")?;
    let mut v = w.args("new");
    if t.get("task").and_then(Value::as_bool).unwrap_or(true) {
        v.push("--task".into());
    }
    if let Some(b) = opt(t, "brief") {
        v.push(format!("--brief={b}"));
    }
    if let Some(o) = opt(t, "owner") {
        plain(o, "owner")?;
        v.push(format!("--owner={o}"));
    }
    if let Some(r) = t.get("reviews").filter(|r| !r.is_null()) {
        let n = r
            .as_u64()
            .ok_or("'reviews' must be a whole number, e.g. 2")?;
        v.push(format!("--reviews={n}"));
    }
    for tag in lists(t, "tags")? {
        v.push(format!("--tag={tag}"));
    }
    v.push("--".into());
    v.push(n.into());
    Ok(v)
}

fn send(v: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// The first line of a successful tool result: what to do next.
fn hint(name: &str) -> &'static str {
    match name {
        "claim" | "next" | "switch" => "edit the files in the path, then exec to test",
        "exec" => "read the output; fix and run again if it failed",
        "promote" => "wait for a reviewer",
        "approve" => "the lead merges it",
        "merge" => "check the merge result",
        "diff" => "read the changes, then approve or demote",
        "read" | "task" | "status" | "events" => "",
        _ => "check the task with task or status",
    }
}

/// Every tool takes an optional `timeout`; exec and wait already declare their own.
fn with_timeout(mut d: Value) -> Value {
    if let Some(p) = d["inputSchema"]["properties"].as_object_mut() {
        p.entry("timeout").or_insert(json!({
            "type": "string",
            "description": "Give up waiting after this long: a number with s, m or h (e.g. 90, 5m).",
        }));
    }
    d
}

/// The optional `timeout` of a tool call, read the way the CLI reads it (0 and overflow refused).
fn limit_arg(a: &Value) -> Result<Option<Duration>, String> {
    match opt(a, "timeout") {
        Some(s) => parse_duration(s).map(Some),
        None => Ok(None),
    }
}

/// The calls running now, by request id, each with its stop flag.
type Calls = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

/// Stops a call: its CLI children are killed, and no later child of it may start.
fn stop_call(stop: &Arc<AtomicBool>, kids: &Mutex<Kids>) {
    let k = kids.lock().unwrap_or_else(PoisonError::into_inner);
    stop.store(true, Ordering::SeqCst);
    // The children belong to the running call; a queued one has none.
    if k.running.as_ref().is_some_and(|r| Arc::ptr_eq(r, stop)) {
        for pid in &k.pids {
            kill_tree(*pid, true);
        }
    }
}

/// Runs a tool on its own thread so ping and other requests still answer.
fn call_async(
    session: Arc<Mutex<Session>>,
    kids: Arc<Mutex<Kids>>,
    calls: Calls,
    id: Value,
    name: String,
    args: Value,
    limit: Option<Duration>,
) {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let key = id.to_string();
    calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.clone(), stop.clone());
    let late = stop.clone();
    thread::spawn(move || {
        let mut s = session.lock().unwrap_or_else(PoisonError::into_inner);
        // A call queued past its timer or its cancel must not start.
        s.who.begin(late);
        let r = s.call(&name, &args);
        drop(s);
        let _ = tx.send(r);
    });
    thread::spawn(move || {
        let deadline = limit.map(|t| std::time::Instant::now() + t);
        let got = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => break Some(r),
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if stop.load(Ordering::SeqCst)
                        || deadline.is_some_and(|d| std::time::Instant::now() >= d)
                    {
                        break None;
                    }
                }
            }
        };
        calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        if got.is_none() {
            stop_call(&stop, &kids);
        }
        let (text, is_error) = got.unwrap_or_else(|| {
            (
                "no result in time: the tool may still be running".into(),
                true,
            )
        });
        send(
            &json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": text}], "isError": is_error}}),
        );
    });
}

/// The event number to follow from: the published one, else the newest (never all history).
fn start_seq(who: &Who) -> u64 {
    fs::read_to_string(who.root.join(".shadow").join("events.seq"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| {
            who.run(&events_args(who, None))
                .stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok()?["seq"].as_u64())
                .max()
                .unwrap_or(0)
        })
}

/// Sends each event after `last` as a `notifications/message`, from one long-lived
/// `events --follow` child; a child that exits is started again from the last seq seen.
fn follow(who: Who, mut last: u64, child: Arc<Mutex<Option<Child>>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        let spawned = Command::new(&who.exe)
            .args(events_args(&who, Some(last)))
            .arg("--follow")
            .arg(format!("--exit-with={}", std::process::id()))
            .current_dir(&who.root)
            .env_remove("SHADOW_CHIEF")
            .env_remove("SHADOW_AGENT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut c) = spawned else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let out = c.stdout.take();
        let mut slot = child.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = Some(c);
        // serve may have stopped between the spawn and this store: kill it here
        if stop.load(Ordering::SeqCst) {
            if let Some(mut c) = slot.take() {
                let _ = c.kill();
            }
            return;
        }
        drop(slot);
        for line in out
            .into_iter()
            .flat_map(|o| BufReader::new(o).lines())
            .map_while(Result::ok)
        {
            let Ok(ev) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let seq = ev["seq"].as_u64().unwrap_or(0);
            if seq > last {
                last = seq;
                send(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "info", "logger": "shadow", "data": ev},
                }));
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
}

/// Leads see their tasks' events (`--leader`), the chief all of them; others see their own.
fn events_args(who: &Who, since: Option<u64>) -> Vec<String> {
    let mut v = match who.role {
        Role::Lead => vec![
            "events".into(),
            "--json".into(),
            "--leader".into(),
            who.agent.clone(),
        ],
        Role::Chief => vec!["events".into(), "--json".into()],
        _ => who.args("events"),
    };
    if let Some(n) = since {
        v.push(format!("--since={n}"));
    }
    v
}

/// Runs the MCP server on stdin and stdout until stdin closes.
pub fn serve(
    lead: bool,
    worker: bool,
    reviewer: bool,
    tags: Vec<String>,
    agent: Option<String>,
    chief: bool,
) -> Result<()> {
    let role = if worker {
        Role::Worker
    } else if reviewer {
        Role::Reviewer
    } else if chief {
        Role::Chief
    } else if lead {
        Role::Lead
    } else {
        bail!("choose --lead, --worker or --reviewer, with --agent <name>");
    };
    let Some(agent) = agent else {
        bail!("shadow mcp needs --agent <name>");
    };
    if let Some(bad) = tags.iter().chain([&agent]).find(|t| t.starts_with('-')) {
        bail!("'{bad}' cannot start with '-'");
    }
    let who = Who {
        role,
        agent: agent_name(&agent)?,
        tags,
        exe: std::env::current_exe()?,
        root: std::env::current_dir()?,
        kids: Arc::default(),
    };
    let session = Arc::new(Mutex::new(Session {
        who: who.clone(),
        current: None,
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let calls: Calls = Arc::default();
    let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let mut following = false;
    let mut buf = Vec::new();
    let mut input = io::stdin().lock();
    loop {
        buf.clear();
        if input
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut buf)?
            == 0
        {
            break;
        }
        if buf.last() != Some(&b'\n') && buf.len() as u64 > MAX_LINE {
            input.skip_until(b'\n')?;
            send(
                &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "line over 4 MiB"}}),
            );
            continue;
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        // from_slice also rejects invalid UTF-8 as a parse error
        let msg: Value = match serde_json::from_slice(&buf) {
            Ok(m) => m,
            Err(_) => {
                send(
                    &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}),
                );
                continue;
            }
        };
        if !msg.is_object() {
            send(
                &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "invalid request"}}),
            );
            continue;
        }
        let method = msg["method"].as_str().unwrap_or_default();
        if method == "notifications/initialized" && !following {
            following = true;
            let last = start_seq(&who);
            let (w, c, st) = (who.clone(), child.clone(), stop.clone());
            thread::spawn(move || follow(w, last, c, st));
            continue;
        }
        if method == "notifications/cancelled" {
            // The client gave up on a call: stop it the way its timer would.
            let key = msg["params"]["requestId"].to_string();
            if let Some(stop) = calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
            {
                stop.store(true, Ordering::SeqCst);
            }
            continue;
        }
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        if !msg["method"].is_string() {
            send(
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32600, "message": "invalid request: no method"}}),
            );
            continue;
        }
        let bad_call = method == "tools/call"
            && (!msg["params"].is_object()
                || !msg["params"]["name"].is_string()
                || !(msg["params"]["arguments"].is_null()
                    || msg["params"]["arguments"].is_object()));
        if bad_call {
            send(
                &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "invalid params"}}),
            );
            continue;
        }
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => {
                let v = params["protocolVersion"]
                    .as_str()
                    .filter(|v| VERSIONS.contains(v))
                    .unwrap_or(VERSIONS[0]);
                json!({
                    "protocolVersion": v,
                    "capabilities": {"tools": {}, "logging": {}},
                    "serverInfo": {"name": "shadow", "version": env!("CARGO_PKG_VERSION")},
                })
            }
            "ping" => json!({}),
            "tools/list" => {
                let tools: Vec<Value> = names(role).map(|n| with_timeout(def(role, n))).collect();
                json!({"tools": tools})
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default().to_string();
                let args = params["arguments"].clone();
                let limit = match limit_arg(&args) {
                    Ok(l) => l.map(|t| match name.as_str() {
                        "exec" | "wait" => t + TOOL_GRACE,
                        _ => t,
                    }),
                    Err(e) => {
                        send(
                            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": e}}),
                        );
                        continue;
                    }
                };
                call_async(
                    session.clone(),
                    who.kids.clone(),
                    calls.clone(),
                    id,
                    name,
                    args,
                    limit,
                );
                continue;
            }
            _ => {
                send(
                    &json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}}),
                );
                continue;
            }
        };
        send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
    stop.store(true, Ordering::SeqCst);
    if let Some(mut c) = child.lock().unwrap_or_else(PoisonError::into_inner).take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    who.kids().closing = true;
    // Children get 3 s to finish before the hard kill.
    let t = std::time::Instant::now();
    while !who.kids().pids.is_empty() && t.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(20));
    }
    for pid in who.kids().pids.clone() {
        kill_tree(pid, true);
    }
    Ok(())
}
