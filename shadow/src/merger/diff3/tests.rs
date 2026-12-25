// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;

fn joined(lines: &[Cow<'_, str>]) -> String {
    lines.join("\n")
}

#[test]
fn non_overlapping_changes_auto_merge() {
    let base = ["a", "b", "c", "d", "e"];
    let ours = ["A", "b", "c", "d", "e"];
    let theirs = ["a", "b", "c", "d", "E"];
    match merge_lines(&base, &ours, &theirs, "ours", "theirs") {
        MergeOutcome::Clean(lines) => assert_eq!(joined(&lines), "A\nb\nc\nd\nE"),
        other => panic!("expected clean merge, got {other:?}"),
    }
}

#[test]
fn overlapping_changes_conflict_with_markers() {
    let base = ["a", "b", "c"];
    let ours = ["a", "OURS", "c"];
    let theirs = ["a", "THEIRS", "c"];
    match merge_lines(&base, &ours, &theirs, "ws", "main") {
        MergeOutcome::Conflicted { lines, conflicts } => {
            assert_eq!(conflicts.len(), 1);
            let joined = joined(&lines);
            assert!(joined.contains("<<<<<<< ws"));
            assert!(joined.contains("======="));
            assert!(joined.contains(">>>>>>> main"));
            let c = &conflicts[0];
            assert_eq!(c.base_snippet, "b");
            assert_eq!(c.ours_snippet, "OURS");
            assert_eq!(c.theirs_snippet, "THEIRS");
        }
        _ => panic!("expected conflict"),
    }
}

#[test]
fn identical_changes_do_not_conflict() {
    let base = ["a", "b"];
    let ours = ["a", "X"];
    let theirs = ["a", "X"];
    assert!(matches!(
        merge_lines(&base, &ours, &theirs, "o", "t"),
        MergeOutcome::Clean(_)
    ));
}

#[test]
fn disjoint_insertions_merge() {
    let base = ["one", "two"];
    let ours = ["start", "one", "two"];
    let theirs = ["one", "two", "end"];
    match merge_lines(&base, &ours, &theirs, "o", "t") {
        MergeOutcome::Clean(lines) => {
            assert_eq!(joined(&lines), "start\none\ntwo\nend");
        }
        _ => panic!("expected clean merge"),
    }
}

#[test]
fn moved_lines_keep_their_order() {
    let base = ["a", "b", "x", "y", "z"];
    let ours = ["a", "b", "x", "y", "Z"];
    let theirs = ["b", "b", "", "x", "y", "z"];
    match merge_lines(&base, &ours, &theirs, "o", "t") {
        MergeOutcome::Clean(lines) => assert_eq!(joined(&lines), "b\nb\n\nx\ny\nZ"),
        other => panic!("expected clean merge, got {other:?}"),
    }
}

#[test]
fn large_files_merge() {
    let base: Vec<String> = (0..30_000).map(|i| i.to_string()).collect();
    let base: Vec<&str> = base.iter().map(String::as_str).collect();
    let (mut ours, mut theirs) = (base.clone(), base.clone());
    (ours[2], ours[29_990]) = ("ours", "ours");
    (theirs[10], theirs[29_900]) = ("theirs", "theirs");
    let MergeOutcome::Clean(lines) = merge_lines(&base, &ours, &theirs, "o", "t") else {
        panic!("expected clean merge");
    };
    assert_eq!([&lines[2], &lines[29_990]], ["ours"; 2]);
    assert_eq!([&lines[10], &lines[29_900]], ["theirs"; 2]);
}

#[test]
fn empty_side_hunk_reports_an_empty_range() {
    // Ours deletes "b" while theirs rewrites it: ours is empty at line 2.
    let base = ["a", "b", "c"];
    let ours = ["a", "c"];
    let theirs = ["a", "B", "c"];
    let MergeOutcome::Conflicted { conflicts, .. } = merge_lines(&base, &ours, &theirs, "o", "t")
    else {
        panic!("expected conflict");
    };
    let c = &conflicts[0];
    assert_eq!((c.base_start, c.base_end), (2, 2));
    assert_eq!((c.ours_start, c.ours_end), (2, 1));
    assert_eq!((c.theirs_start, c.theirs_end), (2, 2));
}

#[test]
fn split_and_join_round_trip() {
    let content = "a\nb\n\n";
    let lines = split_lines(content);
    assert_eq!(lines.join("\n"), content);
    assert!(split_lines("").is_empty());
}

#[test]
fn conflicting_insertions_report_where_they_are() {
    let base = ["a", "b"];
    let ours = ["a", "OURS", "b"];
    let theirs = ["a", "THEIRS", "b"];
    let MergeOutcome::Conflicted { conflicts, .. } = merge_lines(&base, &ours, &theirs, "o", "t")
    else {
        panic!("expected conflict");
    };
    let c = &conflicts[0];
    assert_eq!((c.base_start, c.base_end), (2, 1));
    assert_eq!((c.ours_start, c.ours_end), (2, 2));
    assert_eq!((c.theirs_start, c.theirs_end), (2, 2));
}
