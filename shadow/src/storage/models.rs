// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Serializable data models persisted in the [`redb`](redb) metadata store.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::engine::snapshot::Manifest;

/// Lifecycle state of a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceStatus {
    /// Heartbeat is fresh and the workspace is in use.
    Active,
    /// Changes were merged back into the project root.
    Merged,
}

/// What an agent reports about its task in a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Working,
    /// Promoted: waiting for the approvals of other agents. Records from before
    /// promotion existed said `done`.
    #[serde(alias = "done")]
    Review,
    Approved,
    Failed,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Review => "review",
            Self::Approved => "approved",
            Self::Failed => "failed",
        }
    }
}

/// One step in a task's history: who did it, what it was and why.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub by: Option<String>,
    pub action: String,
    pub text: String,
    pub at: DateTime<Utc>,
}

/// A CoW workspace tracked by the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub id: Uuid,
    pub name: String,
    /// Parent workspace id when this workspace is stacked on another.
    pub parent_id: Option<Uuid>,
    /// Physical directory backing this workspace.
    pub path: String,
    pub created_at: DateTime<Utc>,
    pub status: WorkspaceStatus,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub state: Option<TaskState>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub state_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub synced_at: Option<DateTime<Utc>>,
    /// What the task is for, given when it is created.
    #[serde(default)]
    pub brief: Option<String>,
    #[serde(default)]
    pub notes: Vec<Note>,
    /// Approvals needed before merge; see [`Workspace::reviews_needed`].
    #[serde(default)]
    pub reviews: u32,
    /// The agents that approved this round of review.
    #[serde(default)]
    pub approvals: Vec<String>,
    /// The agent that claimed this task for review, while it has not approved.
    #[serde(default)]
    pub reviewer: Option<String>,
    /// Set on a reviewer's copy of a task: the id of that task.
    #[serde(default)]
    pub review_of: Option<Uuid>,
    /// A copy made by `merge --check`: hidden from every name-based command.
    #[serde(default)]
    pub internal: bool,
    /// Hash of the manifest at `promote`: edits after that void the review.
    #[serde(default)]
    pub reviewed_hash: Option<String>,
    /// The leader in charge of this task; `None` lets any leader act on it.
    #[serde(default)]
    pub leader: Option<String>,
    /// Labels for `claim --tag` and `status --tag`.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl Workspace {
    /// Approvals needed before merge; records from before `reviews` count as one.
    pub fn reviews_needed(&self) -> u32 {
        self.reviews.max(1)
    }

    /// Append a note about a step taken by `by` (`None` for the leader).
    pub fn log(&mut self, by: Option<&str>, action: &str, text: &str) {
        self.notes.push(Note {
            by: by.map(str::to_string),
            action: action.to_string(),
            text: text.to_string(),
            at: Utc::now(),
        });
    }

    /// Move the task to `state`, keep `text` as its summary and note the step.
    pub fn move_to(&mut self, state: TaskState, by: Option<&str>, action: &str, text: &str) {
        self.state = Some(state);
        self.summary = Some(text.to_string());
        self.state_at = Some(Utc::now());
        self.log(by, action, text);
    }
}

/// Who a workspace is for and what it is for, given when it is created.
#[derive(Debug, Default, Clone)]
pub struct Details {
    pub owner: Option<String>,
    pub description: Option<String>,
    pub state: Option<TaskState>,
    pub brief: Option<String>,
    /// Approvals needed before merge; 0 means the default of 1.
    pub reviews: u32,
    pub review_of: Option<Uuid>,
    /// A `merge --check` copy: see [`Workspace::internal`].
    pub internal: bool,
    /// Start with no project files: the caller adds the few it needs (a revert copy).
    pub bare: bool,
    pub leader: Option<String>,
    pub tags: Vec<String>,
}

/// A lightweight internal checkpoint within a workspace timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Commit {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub message: String,
    pub timestamp: DateTime<Utc>,
}

/// One change in the event log: what happened to which workspace, and by whom.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub at: DateTime<Utc>,
    pub kind: String,
    pub workspace: String,
    pub by: Option<String>,
    pub text: String,
    #[serde(default)]
    pub leader: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Owner and reviewer when the event was written, so `events --agent` still finds dropped tasks.
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub reviewer: Option<String>,
}

/// An entry in the append-only operation log, used for `shadow undo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationLog {
    pub id: Uuid,
    pub operation: String,
    pub timestamp: DateTime<Utc>,
    pub details: Option<String>,
    /// `None` when there is nothing to roll back.
    #[serde(default)]
    pub undo: Option<Undo>,
}

/// What `shadow undo` needs to reverse an operation. Files it has to bring back
/// are kept in `.shadow/undo/<operation id>/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Undo {
    Create {
        name: String,
        /// Files as a merge left them; a plain `new` compares with its baseline.
        #[serde(default)]
        merged: Option<Manifest>,
    },
    Drop {
        workspace: Workspace,
        children: Vec<Uuid>,
        /// Checkpoints removed from the log with the workspace.
        #[serde(default)]
        commits: Vec<Commit>,
    },
    Promote {
        workspace: Workspace,
        /// The files as the merge left them in the project root.
        written: Manifest,
        deleted: Vec<String>,
        #[serde(default)]
        commits: Vec<Commit>,
    },
    Commit(Commit),
    /// Holds the checkpoint taken just before restoring.
    Restore(Commit),
    /// The workspace files and baseline a sync changed, as they were before it.
    Sync {
        workspace: Workspace,
        paths: Vec<String>,
        baseline: Manifest,
        /// The synced paths as the sync left them in the workspace.
        #[serde(default)]
        after: Manifest,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_from_before_task_states_still_load() {
        let old = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"dev","parent_id":null,
            "path":"/p","created_at":"2026-01-01T00:00:00Z","status":"Active"}"#;
        let ws: Workspace = serde_json::from_str(old).unwrap();
        assert_eq!((ws.state, ws.summary, ws.state_at), (None, None, None));
    }

    #[test]
    fn done_is_read_as_review() {
        let old = r#"{"id":"00000000-0000-0000-0000-000000000001","name":"dev","parent_id":null,
            "path":"/p","created_at":"2026-01-01T00:00:00Z","status":"Active","state":"done"}"#;
        let ws: Workspace = serde_json::from_str(old).unwrap();
        assert_eq!(ws.state, Some(TaskState::Review));
    }
}
