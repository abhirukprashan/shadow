// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The tools each role may use, as listed to the client, and the arguments of a call.

use std::time::Duration;

use serde_json::{Value, json};

use crate::cli::app::parse_duration;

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
pub enum Role {
    Chief,
    Lead,
    Worker,
    Reviewer,
}

impl Role {
    fn names(self) -> impl Iterator<Item = &'static str> {
        let (base, extra): (_, &[_]) = match self {
            Role::Chief => (LEAD, &["assign_lead"]),
            Role::Lead => (LEAD, &[]),
            Role::Worker => (WORKER, &[]),
            Role::Reviewer => (REVIEWER, &[]),
        };
        base.iter().chain(extra).copied()
    }

    pub(super) fn may_use(self, tool: &str) -> bool {
        self.names().any(|name| name == tool)
    }

    pub(super) fn tools(self) -> Vec<Value> {
        self.names()
            .map(|name| with_timeout(def(self, name)))
            .collect()
    }
}

/// The arguments of a tool call. An error says what to pass instead.
#[derive(Clone, Copy)]
pub(super) struct Args<'a>(pub &'a Value);

impl<'a> Args<'a> {
    pub fn opt(self, key: &str) -> Option<&'a str> {
        self.0.get(key)?.as_str().filter(|s| !s.is_empty())
    }

    pub fn need(self, key: &str) -> Result<&'a str, String> {
        self.opt(key)
            .ok_or_else(|| format!("missing argument '{key}': pass it and call again"))
    }

    /// Like [`Args::need`], for a name, which cannot look like a flag.
    pub fn name(self, key: &str) -> Result<&'a str, String> {
        plain(self.need(key)?, key)
    }

    pub fn opt_name(self, key: &str) -> Result<Option<&'a str>, String> {
        self.opt(key).map(|value| plain(value, key)).transpose()
    }

    pub fn strings(self, key: &str) -> Result<Vec<&'a str>, String> {
        let Some(value) = self.0.get(key).filter(|v| !v.is_null()) else {
            return Ok(vec![]);
        };
        value
            .as_array()
            .and_then(|items| items.iter().map(Value::as_str).collect())
            .ok_or_else(|| format!("'{key}' must be a list of strings"))
    }

    pub fn names(self, key: &str) -> Result<Vec<&'a str>, String> {
        let names = self.strings(key)?;
        names.into_iter().map(|name| plain(name, key)).collect()
    }

    pub fn on(self, key: &str) -> bool {
        self.0.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    /// The optional `timeout`, read the way the CLI reads it (0 and overflow refused).
    pub fn timeout(self) -> Result<Option<Duration>, String> {
        self.opt("timeout").map(parse_duration).transpose()
    }
}

fn plain<'a>(value: &'a str, key: &str) -> Result<&'a str, String> {
    if value.starts_with('-') {
        return Err(format!(
            "'{value}' is not a valid {key}: it cannot start with '-'"
        ));
    }
    Ok(value)
}

/// The first line of a successful tool result: what to do next.
pub(super) fn hint(name: &str) -> &'static str {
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
