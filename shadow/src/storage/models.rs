// SPDX-License-Identifier: GPL-3.0-only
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
}

/// Who a workspace is for and what it is for, given when it is created.
#[derive(Debug, Default, Clone)]
pub struct Details {
    pub owner: Option<String>,
    pub description: Option<String>,
}

/// A lightweight internal checkpoint within a workspace timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Commit {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub message: String,
    pub timestamp: DateTime<Utc>,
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
}
