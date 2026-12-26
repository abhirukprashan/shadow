// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The `--json` answers that `shadow mcp` reads back: one type for both sides.

use serde::{Deserialize, Serialize};

use crate::storage::models::{Note, TaskState};

/// What an agent is to a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Part {
    Owner,
    Reviewer,
}

impl Part {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Reviewer => "reviewer",
        }
    }
}

/// `path`
#[derive(Serialize, Deserialize)]
pub(crate) struct Place {
    pub name: String,
    pub path: String,
}

/// `claim`
#[derive(Serialize, Deserialize)]
pub(crate) struct Claimed {
    pub name: String,
    pub role: String,
    pub path: String,
    /// The reviewer's copy of the task.
    pub review: Option<String>,
    pub brief: Option<String>,
    pub synced: Vec<String>,
    pub needs_sync: Vec<String>,
}

/// A row of `task` without a name: a task the agent holds.
#[derive(Serialize, Deserialize)]
pub(crate) struct Held {
    pub name: String,
    pub state: Option<TaskState>,
    pub role: Part,
}

/// `task <name>`
#[derive(Serialize, Deserialize)]
pub(crate) struct Task {
    pub name: String,
    pub state: Option<TaskState>,
    pub owner: Option<String>,
    pub reviewer: Option<String>,
    pub approvals: Vec<String>,
    pub reviews: u32,
    pub brief: Option<String>,
    pub notes: Vec<Note>,
    pub role: Option<Part>,
    pub leader: Option<String>,
    pub tags: Vec<String>,
}
