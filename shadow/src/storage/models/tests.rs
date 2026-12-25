// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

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
