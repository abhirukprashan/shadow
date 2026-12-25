// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;
use crate::storage::models::WorkspaceStatus;
use tempfile::tempdir;

fn sample_workspace() -> Workspace {
    Workspace {
        id: uuid::Uuid::new_v4(),
        name: "dev".into(),
        parent_id: None,
        path: "/tmp/ws".into(),
        created_at: chrono::Utc::now(),
        status: WorkspaceStatus::Active,
        owner: None,
        description: None,
        state: None,
        summary: None,
        state_at: None,
        synced_at: None,
        brief: None,
        notes: Vec::new(),
        reviews: 1,
        approvals: Vec::new(),
        reviewer: None,
        review_of: None,
        internal: false,
        reviewed_hash: None,
        leader: None,
        tags: Vec::new(),
    }
}

#[test]
fn round_trips_workspace() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("meta.redb")).unwrap();
    let ws = sample_workspace();
    db.put_workspace(&ws).unwrap();
    let all = db.workspaces().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, ws.id);
}

#[test]
fn removes_workspace() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("meta.redb")).unwrap();
    let ws = sample_workspace();
    db.put_workspace(&ws).unwrap();
    db.remove_workspace(&ws.id.to_string()).unwrap();
    assert!(db.workspaces().unwrap().is_empty());
}

#[test]
fn batch_applies_removes_and_puts_atomically() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("meta.redb")).unwrap();
    let old = sample_workspace();
    let fresh = sample_workspace();
    db.put_workspace(&old).unwrap();

    db.apply_workspace_changes(&[old.id.to_string()], std::slice::from_ref(&fresh))
        .unwrap();

    let all = db.workspaces().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, fresh.id);
}

#[test]
fn non_transient_errors_fail_fast() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("meta.redb")).unwrap();
    // A logic error inside with_retry must not be retried with backoff:
    // inject a closure that always fails deterministically and assert the
    // error surfaces immediately (well under the ~180ms total backoff).
    let started = std::time::Instant::now();
    let result: Result<()> = db.with_retry(|_| Err(redb::Error::Corrupted("boom".into())));
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_millis(50));
}

#[test]
fn events_are_pruned_to_the_newest_and_found_backwards() {
    let dir = tempdir().unwrap();
    let db = Db::open(&dir.path().join("meta.redb")).unwrap();
    let ws = sample_workspace();
    for _ in 0..5 {
        db.record_event("kind", &ws, None, "").unwrap();
    }
    db.prune_events(2).unwrap();
    assert_eq!(db.events_after(0).unwrap().len(), 2);
    let (newest, found) = db.newest_events(20, |_| true).unwrap();
    assert_eq!((newest, found.len()), (5, 2));
}
