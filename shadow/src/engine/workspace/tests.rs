// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::undo::records_to_drop;
use super::validate_workspace_name;
use super::*;
use chrono::TimeZone;

#[test]
fn accepts_reasonable_names() {
    for name in ["dev", "feature-auth", "a", "A1", "x_y.z-1", "0ab"] {
        assert!(
            validate_workspace_name(name).is_ok(),
            "should accept {name}"
        );
    }
}

#[test]
fn rejects_traversal_and_separators() {
    for name in [
        "",
        "..",
        ".",
        "../evil",
        "../../../../tmp/evil",
        "a/b",
        "/abs",
        ".hidden",
        "-flag",
        "_x",
        "a..b/..",
        &"x".repeat(65),
        "with space",
        "with\nnewline",
    ] {
        assert!(
            validate_workspace_name(name).is_err(),
            "should reject {name:?}"
        );
    }
}

#[test]
fn records_drop_by_finish_time_and_skip_protected_ones() {
    let at = |s: i64| Utc.timestamp_opt(s, 0).unwrap();
    let (a, b, c, d) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    // Listed out of finish order: `a` finished last, `c` first.
    let finished = [(a, at(40)), (b, at(20)), (c, at(10)), (d, at(30))];
    let none = std::collections::HashSet::new();
    assert_eq!(records_to_drop(&finished, &none, 2), vec![c, b]);
    // The earliest is protected (undo data still kept): the next ones go instead.
    let protected: std::collections::HashSet<Uuid> = [c].into();
    assert_eq!(records_to_drop(&finished, &protected, 2), vec![b, d]);
    assert!(records_to_drop(&finished, &none, 4).is_empty());
}
