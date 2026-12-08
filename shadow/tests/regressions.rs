// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! Parallel CLI use, integration merges against a moving root, and resolving
//! conflicts through the staged files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use shadow::engine::workspace::Engine;
use shadow::merger::conflicts;
use shadow::storage::models::Workspace;

const BIN: &str = env!("CARGO_BIN_EXE_shadow");

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (rel, data) in files {
        fs::write(dir.path().join(rel), data).unwrap();
    }
    dir
}

fn shadow(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(root).args(args);
    cmd
}

fn file(ws: &Workspace, rel: &str) -> PathBuf {
    Path::new(&ws.path).join(rel)
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn shadow_commands_work_while_exec_is_running() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );

    // The inner command runs while the outer `exec` is still alive.
    let out = shadow(
        proj.path(),
        &["exec", "dev", "--", BIN, "commit", "-m", "hi"],
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn simultaneous_commands_wait_for_each_other() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(shadow(proj.path(), &["init"]).status().unwrap().success());

    let children: Vec<_> = (0..8)
        .map(|i| {
            shadow(proj.path(), &["new", &format!("agent{i}")])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let engine = Engine::open(proj.path()).unwrap();
    assert_eq!(engine.list().unwrap().len(), 8);
}

#[test]
fn integration_keeps_root_edits_made_after_branching() {
    let proj = project(&[("a.txt", "1\n2\n3\n4\n5\n"), ("b.txt", "b\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    let beta = engine.create("beta", None).unwrap();

    fs::write(file(&alpha, "a.txt"), "ALPHA\n2\n3\n4\n5\n").unwrap();
    fs::write(file(&beta, "b.txt"), "beta\n").unwrap();
    fs::write(proj.path().join("a.txt"), "1\n2\n3\n4\nROOT\n").unwrap();

    assert!(
        conflicts::integrate(&engine, "alpha", "beta", "out")
            .unwrap()
            .clean
    );
    assert!(conflicts::promote(&engine, "out").unwrap().clean);
    assert_eq!(read(proj.path().join("a.txt")), "ALPHA\n2\n3\n4\nROOT\n");
    assert_eq!(read(proj.path().join("b.txt")), "beta\n");
}

#[test]
fn integration_handles_workspaces_with_different_baselines() {
    for (first, second) in [("old", "new"), ("new", "old")] {
        let proj = project(&[("shared.txt", "v1\n"), ("gone.txt", "x\n")]);
        let engine = Engine::open(proj.path()).unwrap();
        let old = engine.create("old", None).unwrap();
        fs::write(proj.path().join("shared.txt"), "v2\n").unwrap();
        fs::write(proj.path().join("added.txt"), "added\n").unwrap();
        fs::remove_file(proj.path().join("gone.txt")).unwrap();
        let new = engine.create("new", None).unwrap();
        fs::write(file(&old, "old.txt"), "old\n").unwrap();
        fs::write(file(&new, "new.txt"), "new\n").unwrap();

        assert!(
            conflicts::integrate(&engine, first, second, "out")
                .unwrap()
                .clean
        );
        let out = engine.find("out").unwrap();
        assert_eq!(read(file(&out, "shared.txt")), "v2\n");
        assert_eq!(read(file(&out, "added.txt")), "added\n");
        assert!(!file(&out, "gone.txt").exists());
        assert_eq!(read(file(&out, "old.txt")), "old\n");
        assert_eq!(read(file(&out, "new.txt")), "new\n");
    }
}

/// `dev` and the root both edited `f.txt` and `g.txt`.
fn conflicted() -> (tempfile::TempDir, Engine, Workspace) {
    let proj = project(&[("f.txt", "base\n"), ("g.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    for name in ["f.txt", "g.txt"] {
        fs::write(file(&ws, name), "ours\n").unwrap();
        fs::write(proj.path().join(name), "theirs\n").unwrap();
    }
    let report = conflicts::promote(&engine, "dev").unwrap();
    assert_eq!(report.conflicts.len(), 2);
    (proj, engine, ws)
}

#[test]
fn resolved_staged_files_are_used_when_the_merge_is_retried() {
    let (proj, engine, _) = conflicted();
    let staging = engine.staging_dir().to_path_buf();

    // Resolve one file, leave the other half done.
    fs::write(staging.join("f.txt"), "resolved\n").unwrap();
    let partial = format!("partial\n{}", read(staging.join("g.txt")));
    fs::write(staging.join("g.txt"), &partial).unwrap();

    let report = conflicts::promote(&engine, "dev").unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, "g.txt");
    assert_eq!(
        read(staging.join("g.txt")),
        partial,
        "partial work was lost"
    );
    assert_eq!(
        read(proj.path().join("f.txt")),
        "theirs\n",
        "root was touched"
    );

    fs::write(staging.join("g.txt"), "also resolved\n").unwrap();
    assert!(conflicts::promote(&engine, "dev").unwrap().clean);
    assert_eq!(read(proj.path().join("f.txt")), "resolved\n");
    assert_eq!(read(proj.path().join("g.txt")), "also resolved\n");
    assert!(!engine.conflicts_json_path().exists());
}

#[test]
fn stale_resolution_never_overwrites_newer_root_edits() {
    let (proj, engine, _) = conflicted();
    for name in ["f.txt", "g.txt"] {
        fs::write(engine.staging_dir().join(name), "resolved\n").unwrap();
    }
    fs::write(proj.path().join("f.txt"), "newer\n").unwrap();

    let report = conflicts::promote(&engine, "dev").unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, "f.txt");
    assert_eq!(read(proj.path().join("f.txt")), "newer\n");
}

#[test]
fn wiping_staging_does_not_count_as_resolving() {
    let (proj, engine, _) = conflicted();
    fs::remove_dir_all(engine.staging_dir()).unwrap();
    assert_eq!(
        conflicts::promote(&engine, "dev").unwrap().conflicts.len(),
        2
    );
    assert_eq!(read(proj.path().join("f.txt")), "theirs\n");
}

#[test]
fn unrelated_merge_does_not_discard_a_resolution() {
    let (proj, engine, _) = conflicted();
    for name in ["f.txt", "g.txt"] {
        fs::write(engine.staging_dir().join(name), "resolved\n").unwrap();
    }
    let other = engine.create("other", None).unwrap();
    fs::write(file(&other, "h.txt"), "h\n").unwrap();
    assert!(conflicts::promote(&engine, "other").unwrap().clean);

    assert!(conflicts::promote(&engine, "dev").unwrap().clean);
    assert_eq!(read(proj.path().join("f.txt")), "resolved\n");
}

#[test]
fn integration_conflicting_with_root_and_both_sides_can_be_resolved() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let a = engine.create("a", None).unwrap();
    let b = engine.create("b", None).unwrap();
    fs::write(file(&a, "f.txt"), "a\n").unwrap();
    fs::write(file(&b, "f.txt"), "b\n").unwrap();
    fs::write(proj.path().join("f.txt"), "root\n").unwrap();
    let staged = engine.staging_dir().join("f.txt");

    // First b against root, then a against that resolution.
    assert!(
        !conflicts::integrate(&engine, "a", "b", "out")
            .unwrap()
            .clean
    );
    assert!(read(&staged).contains(">>>>>>> root"));
    fs::write(&staged, "b+root\n").unwrap();
    assert!(
        !conflicts::integrate(&engine, "a", "b", "out")
            .unwrap()
            .clean
    );
    assert!(read(&staged).contains("b+root"));
    fs::write(&staged, "a+b+root\n").unwrap();
    assert!(
        conflicts::integrate(&engine, "a", "b", "out")
            .unwrap()
            .clean
    );

    let out = engine.find("out").unwrap();
    assert_eq!(read(file(&out, "f.txt")), "a+b+root\n");
}
