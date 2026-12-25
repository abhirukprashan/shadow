// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! What each tool does.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::client::{Call, Reply, Run, Who};
use super::tools::{Args, Role, hint};
use crate::engine::workspace::review_copy_name;

const READ_LIMIT: u64 = 200 * 1024;

pub(super) struct Session {
    pub who: Who,
    /// The workspace this session works in: the task for a reviewer.
    current: Option<String>,
}

impl Session {
    pub fn new(who: Who) -> Self {
        Session { who, current: None }
    }

    pub fn call(&mut self, name: &str, args: &Value) -> Reply {
        if !self.who.role.may_use(name) {
            return Err(no_tool(name));
        }
        let args = Args(args);
        let text = match self.who.role {
            Role::Chief | Role::Lead => self.lead(name, args),
            Role::Worker => self.worker(name, args),
            Role::Reviewer => self.reviewer(name, args),
        }?;
        Ok(match hint(name) {
            "" => format!("{name} ok\n{text}"),
            next => format!("{name} ok; next: {next}\n{text}"),
        })
    }

    fn current(&self) -> Result<&str, String> {
        self.current
            .as_deref()
            .ok_or_else(|| "claim or switch to a workspace first".to_string())
    }

    fn lead(&self, name: &str, args: Args) -> Reply {
        let who = &self.who;
        match name {
            "new" => new_task(who, args)?.reply(),
            "new_tasks" => new_tasks(who, args),
            "status" => {
                let call = who.call(name);
                if args.on("full") {
                    call.arg("--full")
                } else {
                    call
                }
                .reply()
            }
            "task" | "drop" | "revert" => who.call(name).value(args.name("workspace")?).reply(),
            "wait" => who
                .call(name)
                .set("timeout", args.opt("timeout").unwrap_or("5m"))
                .set_some("state", args.opt("state"))
                .values(args.names("workspaces")?)
                .reply(),
            "diff" => diff(who, args.name("workspace")?, args.opt("path")),
            "merge" => merge(who, args),
            "conflicts" => who.call(name).values(args.opt_name("workspace")?).reply(),
            "resolve" => who
                .call(name)
                .set("take", args.name("take")?)
                .value(args.name("workspace")?)
                .value(args.need("path")?)
                .reply(),
            "sync" => sync(who, args.name("workspace")?),
            "sync_all" => who.call("sync").arg("--all").reply(),
            "demote" => who
                .call(name)
                .set("message", args.need("findings")?)
                .value(args.name("workspace")?)
                .reply(),
            "reassign" => who
                .call(name)
                .value(args.name("workspace")?)
                .value(args.name("agent")?)
                .reply(),
            "undo" => who.call(name).reply(),
            "events" => who.events(args.0["since"].as_u64()).reply(),
            "assign_lead" => assign_lead(who, args),
            _ => Err(no_tool(name)),
        }
    }

    fn worker(&mut self, name: &str, args: Args) -> Reply {
        match name {
            "claim" => self.claim(args),
            "next" => self.next(),
            "switch" => self.switch(args.name("workspace")?),
            "task" | "diff" => self.who.call(name).value(self.current()?).reply(),
            "exec" => exec(&self.who, self.current()?, args),
            "commit" => self
                .who
                .call(name)
                .set("message", args.need("message")?)
                .value(self.current()?)
                .reply(),
            "restore" => self.who.call(name).value(args.name("checkpoint")?).reply(),
            "sync" => sync(&self.who, self.current()?),
            "promote" => self.finish(name, args.need("summary")?),
            "fail" => self.finish(name, args.need("reason")?),
            "release" => self.finish(name, args.need("note")?),
            _ => Err(no_tool(name)),
        }
    }

    fn reviewer(&mut self, name: &str, args: Args) -> Reply {
        match name {
            "claim" => self.claim(args),
            "next" => self.next(),
            "task" => self.who.call(name).value(self.current()?).reply(),
            "diff" => diff(&self.who, self.current()?, args.opt("path")),
            "read" => {
                let rel = args.need("path")?;
                let found = self.who.call("path").value(self.current()?).run().json();
                let root = found["path"]
                    .as_str()
                    .ok_or("cannot find the task's workspace: check it with task")?;
                read(Path::new(root), rel)
            }
            "exec" => {
                let copy = review_copy_name(self.current()?, &self.who.agent);
                exec(&self.who, &copy, args)
            }
            "approve" => self.finish(name, args.need("notes")?),
            "demote" => self.finish(name, args.need("findings")?),
            "release" => self.finish(name, args.need("note")?),
            _ => Err(no_tool(name)),
        }
    }

    /// A step that ends the hold on the current task, with the message it takes.
    fn finish(&mut self, step: &str, message: &str) -> Reply {
        let call = self.who.call(step).set("message", message);
        let run = call.value(self.current()?).run();
        if run.ok {
            self.current = None;
        }
        run.reply()
    }

    fn switch(&mut self, ws: &str) -> Reply {
        let mine = self.who.call("task").run().json();
        if find(&mine, |task| task["name"] == ws).is_none() {
            return Err(format!(
                "'{ws}' is not your task: claim one first, or switch to one listed by task"
            ));
        }
        let sync = self.who.call("sync").arg("--clean-only").value(ws).run();
        self.current = Some(ws.to_string());
        let text = format!("switched to {ws}\n{}", sync.text);
        if sync.ok { Ok(text) } else { Err(text) }
    }

    /// Claim a task and say what it holds, in one result.
    fn claim(&mut self, args: Args) -> Reply {
        // A misspelled argument must not fall back to "any task".
        let mut keys = args.0.as_object().into_iter().flat_map(|o| o.keys());
        if let Some(k) = keys.find(|k| !["workspace", "timeout"].contains(&k.as_str())) {
            return Err(format!("unknown argument '{k}': claim takes 'workspace'"));
        }
        if !matches!(args.0["workspace"], Value::Null | Value::String(_)) {
            return Err("'workspace' must be a string".into());
        }
        let who = &self.who;
        let reviewing = who.role == Role::Reviewer;
        let role = if reviewing { "reviewer" } else { "worker" };
        let call = who.call("claim").set("role", role);
        let run = who
            .tags
            .iter()
            .fold(call, |call, tag| call.set("tag", tag))
            .values(args.opt_name("workspace")?)
            .run();
        if !run.ok {
            return run.reply();
        }
        let claimed = run.json();
        let name = claimed["name"].as_str().unwrap_or_default();
        let task = who.call("task").value(name).run().json();
        let mut text = format!(
            "claimed {name} ({role})\npath: {}\nbrief: {}\ncatch-up: {} synced, {} need sync\n",
            claimed["path"].as_str().unwrap_or("-"),
            claimed["brief"].as_str().unwrap_or("-"),
            claimed["synced"].as_array().map_or(0, Vec::len),
            claimed["needs_sync"].as_array().map_or(0, Vec::len),
        );
        if reviewing {
            let diff = who.call("diff").value(name).run();
            text += &format!("changed: {}\n", changed_list(&diff));
        }
        text += &notes_text(&task["notes"]);
        self.current = Some(name.to_string());
        Ok(text)
    }

    /// The current task with its notes, or a claim when there is none.
    fn next(&mut self) -> Reply {
        if self.current.is_none() {
            self.current = self.held();
        }
        let Some(current) = &self.current else {
            return self.claim(Args(&Value::Null));
        };
        let run = self.who.call("task").value(current).run();
        if !run.ok {
            return run.reply();
        }
        Ok(format!(
            "current {current}\n{}",
            notes_text(&run.json()["notes"])
        ))
    }

    /// The task this agent holds, which the session forgot in a restart.
    fn held(&self) -> Option<String> {
        let (role, state) = match self.who.role {
            Role::Reviewer => ("reviewer", "review"),
            _ => ("owner", "working"),
        };
        let mine = self.who.call("task").run().json();
        let held = find(&mine, |task| task["role"] == role && task["state"] == state)?;
        held["name"].as_str().map(String::from)
    }
}

fn no_tool(name: &str) -> String {
    format!("no tool '{name}' for this role")
}

fn find(list: &Value, wanted: impl Fn(&Value) -> bool) -> Option<&Value> {
    list.as_array()?.iter().find(|item| wanted(item))
}

fn new_task<'w>(who: &'w Who, args: Args) -> Result<Call<'w>, String> {
    let name = args.name("name")?;
    let mut call = who.call("new");
    if args.0["task"].as_bool().unwrap_or(true) {
        call = call.arg("--task");
    }
    let reviews = match &args.0["reviews"] {
        Value::Null => None,
        n => Some(
            n.as_u64()
                .ok_or("'reviews' must be a whole number, e.g. 2")?,
        ),
    };
    call = call
        .set_some("brief", args.opt("brief"))
        .set_some("owner", args.opt_name("owner")?)
        .set_some("reviews", reviews);
    for tag in args.names("tags")? {
        call = call.set("tag", tag);
    }
    Ok(call.value(name))
}

fn new_tasks(who: &Who, args: Args) -> Reply {
    let tasks = args.0["tasks"]
        .as_array()
        .ok_or("missing argument 'tasks': pass an array of {name, brief, owner, reviews, tags}")?;
    // Argument types are checked first; the CLI checks names and tags as it goes.
    let calls = tasks
        .iter()
        .map(|task| Ok((Args(task).name("name")?, new_task(who, Args(task))?)))
        .collect::<Result<Vec<_>, String>>()?;
    let mut made = Vec::new();
    for (name, call) in calls {
        let run = call.run();
        if !run.ok {
            return Err(format!(
                "stopped at '{name}': {}\nmade: {}",
                run.text,
                made.join(", ")
            ));
        }
        made.push(name);
    }
    Ok(format!("made {}: {}", made.len(), made.join(", ")))
}

fn merge(who: &Who, args: Args) -> Reply {
    let mut call = who.call("merge");
    for (key, flag) in [
        ("approved", "--approved"),
        ("continue", "--continue"),
        ("abort", "--abort"),
        ("dry_run", "--dry-run"),
        ("force", "--force"),
    ] {
        if args.on(key) {
            call = call.arg(flag);
        }
    }
    let mut run = call
        .set_some("check", args.opt("check"))
        .values(args.names("workspaces")?)
        .run();
    if !run.ok && run.text.contains("merge --continue") {
        run.text += "\n(here: merge with continue=true or abort=true)";
    }
    run.reply()
}

/// Give a task another leader and keep its owner.
fn assign_lead(who: &Who, args: Args) -> Reply {
    let ws = args.name("workspace")?;
    let task = who.call("task").value(ws).run().json();
    let owner = task["owner"]
        .as_str()
        .ok_or("the task has no owner: reassign it to an agent first")?;
    who.call("reassign")
        .set("lead", args.name("lead")?)
        .value(ws)
        .value(owner)
        .reply()
}

/// `sync`, naming the next step when it leaves conflicts (the CLI says it only without `--json`).
fn sync(who: &Who, ws: &str) -> Reply {
    let mut run = who.call("sync").value(ws).run();
    if find(&run.json()["conflicts"], |_| true).is_some() {
        let task = who.call("task").value(ws).run().json();
        run.text += match (who.role, task["state"].is_null()) {
            (Role::Worker, _) => "\nremove the conflict markers in those files, then promote",
            (_, true) => "\nresolve them (resolve tool), then merge",
            (_, false) => {
                "\nresolve them (resolve tool, take edited|workspace|project), then promote"
            }
        };
    }
    run.reply()
}

/// The CLI's text diff for a task, cut to the paths that start with `path`.
fn diff(who: &Who, ws: &str, path: Option<&str>) -> Reply {
    who.call("diff")
        .text()
        .set_some("path", path)
        .value(ws)
        .reply()
}

fn exec(who: &Who, ws: &str, args: Args) -> Reply {
    let command = args.strings("command")?;
    if command.is_empty() {
        return Err(
            "missing argument 'command': pass it as an array, e.g. [\"cargo\", \"test\"]".into(),
        );
    }
    who.call("exec")
        .set("timeout", args.opt("timeout").unwrap_or("10m"))
        .set("exit-with", std::process::id())
        .arg(ws)
        .values(command)
        .run()
        .reply_with_tail()
}

/// The file `rel` of the workspace at `root`, which must not lead out of it.
fn read(root: &Path, rel: &str) -> Reply {
    if !Path::new(rel)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(
            "path must be relative and stay inside the workspace: use a path from diff".into(),
        );
    }
    let mut full = PathBuf::from(root);
    for part in Path::new(rel).components() {
        full.push(part);
        if full.is_symlink() {
            return Err(format!("{rel} passes through a link: links are not read"));
        }
    }
    let missing = |e| format!("{rel}: {e}; check the name with diff");
    let real = fs::canonicalize(&full).map_err(missing)?;
    if !real.starts_with(fs::canonicalize(root).map_err(|e| e.to_string())?) {
        return Err(format!("{rel} leaves the workspace"));
    }
    let len = fs::metadata(&full).map_err(missing)?.len();
    if len > READ_LIMIT {
        return Err(format!(
            "{rel} is {len} bytes, over the 200 KB read limit: exec a command to read part of it"
        ));
    }
    let bytes = fs::read(&full).map_err(|e| format!("{rel}: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn changed_list(r: &Run) -> String {
    r.json()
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
