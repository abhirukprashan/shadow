// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The tools each role may use, as listed to the client, and the arguments of a call.

use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::cli::app::parse_duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Chief,
    Lead,
    Worker,
    Reviewer,
}

impl Role {
    fn table(self) -> impl Iterator<Item = &'static Tool> {
        let tables: &[&[Tool]] = match self {
            Role::Chief => &[LEAD, CHIEF],
            Role::Lead => &[LEAD],
            Role::Worker => &[WORKER],
            Role::Reviewer => &[REVIEWER],
        };
        tables.iter().copied().flatten()
    }

    pub(super) fn may_use(self, tool: &str) -> bool {
        self.table().any(|t| t.name == tool)
    }

    pub(super) fn tools(self) -> Vec<Value> {
        self.table().map(Tool::schema).collect()
    }
}

struct Tool {
    name: &'static str,
    about: &'static str,
    params: &'static [Param],
}

struct Param {
    name: &'static str,
    about: &'static str,
    kind: Kind,
    required: bool,
}

enum Kind {
    Text,
    Number,
    Flag,
    Texts,
    Objects,
    OneOf(&'static [&'static str]),
}

impl Tool {
    fn schema(&self) -> Value {
        // exec and wait describe a timeout of their own.
        let timeout = (!self.params.iter().any(|p| p.name == TIMEOUT.name)).then_some(&TIMEOUT);
        let props: Map<String, Value> = self
            .params
            .iter()
            .chain(timeout)
            .map(|p| (p.name.to_string(), p.schema()))
            .collect();
        let required = self.params.iter().filter(|p| p.required);
        json!({
            "name": self.name,
            "description": self.about,
            "inputSchema": {
                "type": "object",
                "properties": props,
                "required": required.map(|p| p.name).collect::<Vec<_>>(),
            },
        })
    }
}

impl Param {
    const fn new(name: &'static str, kind: Kind, about: &'static str) -> Self {
        Param {
            name,
            about,
            kind,
            required: false,
        }
    }

    const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    fn schema(&self) -> Value {
        let mut schema = match self.kind {
            Kind::Text => json!({"type": "string"}),
            Kind::Number => json!({"type": "integer"}),
            Kind::Flag => json!({"type": "boolean"}),
            Kind::Texts => json!({"type": "array", "items": {"type": "string"}}),
            Kind::Objects => json!({"type": "array", "items": {"type": "object"}}),
            Kind::OneOf(values) => json!({"type": "string", "enum": values}),
        };
        if !self.about.is_empty() {
            schema["description"] = self.about.into();
        }
        schema
    }
}

const fn text(name: &'static str, about: &'static str) -> Param {
    Param::new(name, Kind::Text, about)
}

const fn flag(name: &'static str, about: &'static str) -> Param {
    Param::new(name, Kind::Flag, about)
}

const fn texts(name: &'static str, about: &'static str) -> Param {
    Param::new(name, Kind::Texts, about)
}

/// The arguments of a tool call. An error says what to pass instead.
#[derive(Clone, Copy)]
pub(super) struct Args<'a>(pub &'a Value);

impl<'a> Args<'a> {
    pub const NONE: Self = Args(&Value::Null);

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

    pub fn flag(self, key: &str) -> Option<bool> {
        self.0.get(key)?.as_bool()
    }

    pub fn on(self, key: &str) -> bool {
        self.flag(key).unwrap_or(false)
    }

    pub fn number(self, key: &str) -> Result<Option<u64>, String> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(n) => n
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("'{key}' must be a whole number, e.g. 2")),
        }
    }

    pub fn objects(self, key: &str) -> Option<Vec<Self>> {
        Some(self.0.get(key)?.as_array()?.iter().map(Args).collect())
    }

    /// Refuse all but a text `key`: a misspelled argument must not mean "any task".
    pub fn only_text(self, key: &str) -> Result<(), String> {
        for (name, value) in self.0.as_object().into_iter().flatten() {
            if name != key && name != TIMEOUT.name {
                return Err(format!("unknown argument '{name}': claim takes '{key}'"));
            }
            if !matches!(value, Value::Null | Value::String(_)) {
                return Err(format!("'{name}' must be a string"));
            }
        }
        Ok(())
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

const TIMEOUT: Param = text(
    "timeout",
    "Give up waiting after this long: a number with s, m or h (e.g. 90, 5m).",
);
const WORKSPACE: Param = text("workspace", "Workspace (task) name.");

const LEAD: &[Tool] = &[
    Tool {
        name: "new",
        about: "Create a task for an agent (the default) or a plain workspace (task=false). Call to start work.",
        params: &[
            text("name", "Task name.").required(),
            text("brief", "What the task is for."),
            text("owner", "Agent that works on it."),
            Param::new(
                "reviews",
                Kind::Number,
                "Approvals needed before merge (default 1).",
            ),
            flag("task", "false for a plain workspace."),
            texts("tags", "Tags that claim and status select by."),
        ],
    },
    Tool {
        name: "new_tasks",
        about: "Create several tasks in one call; stops at the first that fails and says which were made.",
        params: &[Param::new(
            "tasks",
            Kind::Objects,
            "Each {name, brief?, owner?, reviews?, tags?: [string]}.",
        )
        .required()],
    },
    Tool {
        name: "status",
        about: "List workspaces and their states. Call to see what is running.",
        params: &[flag("full", "Also each brief and its notes.")],
    },
    Tool {
        name: "task",
        about: "Show one task's brief, state, owner and notes.",
        params: &[WORKSPACE.required()],
    },
    Tool {
        name: "wait",
        about: "Wait until tasks are in review, approved or failed. Call after new_tasks to block on results.",
        params: &[
            texts("workspaces", "Names; none means every active task."),
            Param::new("state", Kind::OneOf(&["review", "approved", "failed"]), ""),
            text("timeout", "Like 90, 5m or 2h (default 5m)."),
        ],
    },
    Tool {
        name: "diff",
        about: "Show the files a task changed. Call before merge to review it.",
        params: &[
            WORKSPACE.required(),
            text("path", "Only paths starting with this."),
        ],
    },
    Tool {
        name: "merge",
        about: "Merge approved tasks into the project. Call with approved=true, or workspaces; use dry_run first if unsure.",
        params: &[
            texts("workspaces", "Workspaces, merged in order."),
            flag(
                "approved",
                "Merge every approved task, first come first served.",
            ),
            flag("continue", "Go on after a conflict stopped a queue."),
            flag("abort", "Forget the pending conflicts of a merge."),
            flag("dry_run", "Show what would change; change nothing."),
            flag("force", "Merge a task still marked working."),
            text(
                "check",
                "Shell command run on the merged result first; a failure merges nothing.",
            ),
        ],
    },
    Tool {
        name: "conflicts",
        about: "List the conflicts of pending merges.",
        params: &[WORKSPACE],
    },
    Tool {
        name: "resolve",
        about: "Take one side's whole file, or your hand edit, for a conflict; then merge again.",
        params: &[
            WORKSPACE.required(),
            text("path", "The conflicted path.").required(),
            text(
                "take",
                "'project', the source workspace name, or 'edited' to keep a hand-resolved file.",
            )
            .required(),
        ],
    },
    Tool {
        name: "sync",
        about: "Bring the project's changes into a workspace; use when a merge left it behind.",
        params: &[WORKSPACE.required()],
    },
    Tool {
        name: "sync_all",
        about: "Sync every idle task that has no conflicts.",
        params: &[],
    },
    Tool {
        name: "demote",
        about: "Send a task in review back to work with findings.",
        params: &[
            WORKSPACE.required(),
            text("findings", "What must change.").required(),
        ],
    },
    Tool {
        name: "reassign",
        about: "Give a task to another agent.",
        params: &[
            WORKSPACE.required(),
            text("agent", "The new owner.").required(),
        ],
    },
    Tool {
        name: "drop",
        about: "Remove a workspace without merging it.",
        params: &[WORKSPACE.required()],
    },
    Tool {
        name: "undo",
        about: "Roll back the latest operation of anyone.",
        params: &[],
    },
    Tool {
        name: "revert",
        about: "Take the latest merge of a workspace back with a new merge.",
        params: &[WORKSPACE.required()],
    },
    Tool {
        name: "events",
        about: "List events after a number (seq), in JSON Lines.",
        params: &[Param::new(
            "since",
            Kind::Number,
            "Only events after this seq.",
        )],
    },
];

const CHIEF: &[Tool] = &[Tool {
    name: "assign_lead",
    about: "Hand a task to a leader too (the chief only).",
    params: &[
        WORKSPACE.required(),
        text("lead", "The leader's name.").required(),
    ],
}];

const WORKER: &[Tool] = &[
    CLAIM,
    NEXT,
    Tool {
        name: "switch",
        about: "Make one of your own tasks current, and sync it with the project.",
        params: &[WORKSPACE.required()],
    },
    TASK,
    EXEC,
    Tool {
        name: "diff",
        about: "Show the files you changed.",
        params: &[],
    },
    Tool {
        name: "commit",
        about: "Save a checkpoint of your workspace.",
        params: &[text("message", "What the checkpoint holds.").required()],
    },
    Tool {
        name: "restore",
        about: "Put your files back to a checkpoint.",
        params: &[text("checkpoint", "Checkpoint id from the commit.").required()],
    },
    Tool {
        name: "sync",
        about: "Bring the project's changes into your workspace; call at a safe point.",
        params: &[],
    },
    Tool {
        name: "promote",
        about: "Call after you have edited and tested; freezes the task for review.",
        params: &[text("summary", "One-line summary of the change.").required()],
    },
    Tool {
        name: "fail",
        about: "Mark your task as failed, with the reason.",
        params: &[text("reason", "Why it cannot be done.").required()],
    },
    RELEASE,
];

const REVIEWER: &[Tool] = &[
    CLAIM,
    NEXT,
    TASK,
    Tool {
        name: "diff",
        about: "Show the files the task changed; the path filter shows one file.",
        params: &[text("path", "Only paths starting with this.")],
    },
    Tool {
        name: "read",
        about: "Read a file of the task's workspace (up to 200 KB).",
        params: &[text("path", "Path relative to the workspace.").required()],
    },
    EXEC,
    Tool {
        name: "approve",
        about: "Approve the task after you tested it in your copy.",
        params: &[text("notes", "What you checked.").required()],
    },
    Tool {
        name: "demote",
        about: "Send the task back to work with your findings.",
        params: &[text("findings", "What must change.").required()],
    },
    RELEASE,
];

// Tools that workers and reviewers share.
const CLAIM: Tool = Tool {
    name: "claim",
    about: "Claim the next task waiting for you, or the one named. Call first; then edit files in the path it returns.",
    params: &[text("workspace", "Claim exactly this task.")],
};
const NEXT: Tool = Tool {
    name: "next",
    about: "Return your current task with its notes, or claim one if you have none.",
    params: &[],
};
const TASK: Tool = Tool {
    name: "task",
    about: "Show your current task's brief, state and notes.",
    params: &[],
};
const EXEC: Tool = Tool {
    name: "exec",
    about: "Run a command in your workspace (or review copy) and get its output. Call to test.",
    params: &[
        texts("command", "The program and its arguments.").required(),
        text("timeout", "Like 90, 5m or 2h (default 10m)."),
    ],
};
const RELEASE: Tool = Tool {
    name: "release",
    about: "Give your current task back to the queue.",
    params: &[text("note", "Why.").required()],
};
