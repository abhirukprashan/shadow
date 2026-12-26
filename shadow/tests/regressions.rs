// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Parallel CLI use, integration merges against a moving root, resolving
//! conflicts through the staged files, checkpoints, undo, and what is tracked.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests make their own files and read any answer"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use shadow::engine::workspace::Engine;
use shadow::merger::conflicts;
use shadow::merger::merger::Staged;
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

/// What is staged for the merge of `dev`.
fn staged(engine: &Engine, writes: &[String]) -> Staged {
    Staged {
        dir: engine.staging_dir("dev"),
        writes: writes.to_vec(),
        ..Staged::default()
    }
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
        conflicts::integrate(&engine, "alpha", "beta", "out", false)
            .unwrap()
            .clean
    );
    assert!(conflicts::promote(&engine, "out", false).unwrap().clean);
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
            conflicts::integrate(&engine, first, second, "out", false)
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
    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert_eq!(report.conflicts.len(), 2);
    (proj, engine, ws)
}

#[test]
fn resolved_staged_files_are_used_when_the_merge_is_retried() {
    let (proj, engine, _) = conflicted();
    let staging = engine.staging_dir("dev");

    // Resolve one file, leave the other half done.
    fs::write(staging.join("f.txt"), "resolved\n").unwrap();
    let partial = format!("partial\n{}", read(staging.join("g.txt")));
    fs::write(staging.join("g.txt"), &partial).unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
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
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("f.txt")), "resolved\n");
    assert_eq!(read(proj.path().join("g.txt")), "also resolved\n");
    assert!(!engine.conflicts_json_path("dev").exists());
}

#[test]
fn stale_resolution_never_overwrites_newer_root_edits() {
    let (proj, engine, _) = conflicted();
    for name in ["f.txt", "g.txt"] {
        fs::write(engine.staging_dir("dev").join(name), "resolved\n").unwrap();
    }
    fs::write(proj.path().join("f.txt"), "newer\n").unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, "f.txt");
    assert_eq!(read(proj.path().join("f.txt")), "newer\n");
}

#[test]
fn wiping_staging_does_not_count_as_resolving() {
    let (proj, engine, _) = conflicted();
    fs::remove_dir_all(engine.staging_dir("dev")).unwrap();
    assert_eq!(
        conflicts::promote(&engine, "dev", false)
            .unwrap()
            .conflicts
            .len(),
        2
    );
    assert_eq!(read(proj.path().join("f.txt")), "theirs\n");
}

#[test]
fn unrelated_merge_does_not_discard_a_resolution() {
    let (proj, engine, _) = conflicted();
    for name in ["f.txt", "g.txt"] {
        fs::write(engine.staging_dir("dev").join(name), "resolved\n").unwrap();
    }
    let other = engine.create("other", None).unwrap();
    fs::write(file(&other, "h.txt"), "h\n").unwrap();
    assert!(conflicts::promote(&engine, "other", false).unwrap().clean);

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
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
    let staged = engine.staging_dir("a+b").join("f.txt");

    // First b against root, then a against that resolution.
    assert!(
        !conflicts::integrate(&engine, "a", "b", "out", false)
            .unwrap()
            .clean
    );
    assert!(read(&staged).contains(">>>>>>> root"));
    fs::write(&staged, "b+root\n").unwrap();
    assert!(
        !conflicts::integrate(&engine, "a", "b", "out", false)
            .unwrap()
            .clean
    );
    assert!(read(&staged).contains("b+root"));
    fs::write(&staged, "a+b+root\n").unwrap();
    assert!(
        conflicts::integrate(&engine, "a", "b", "out", false)
            .unwrap()
            .clean
    );

    let out = engine.find("out").unwrap();
    assert_eq!(read(file(&out, "f.txt")), "a+b+root\n");
}

#[test]
fn conflicted_merge_exits_with_an_error() {
    let (proj, engine, _) = conflicted();
    drop(engine);
    let out = shadow(proj.path(), &["merge", "dev"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("2 conflicted file(s)"));
}

#[test]
fn diff_compares_with_the_baseline_and_survives_binary_files() {
    let proj = project(&[("f.txt", "old\n"), ("bin", "a\0b")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "new\n").unwrap();
    fs::write(file(&ws, "bin"), [0, 255]).unwrap();
    fs::remove_file(proj.path().join("bin")).unwrap();
    fs::write(proj.path().join("f.txt"), "root\n").unwrap();
    drop(engine);

    let out = shadow(proj.path(), &["diff", "dev"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(text.contains("- old") && text.contains("+ new"), "{text}");
    assert!(!text.contains("root"), "{text}");
    assert!(text.contains("binary content differs"), "{text}");
}

#[test]
fn source_folders_called_target_are_kept_and_build_output_is_not() {
    let proj = project(&[("Cargo.toml", "")]);
    for dir in ["src/target", "target", "sub/target"] {
        fs::create_dir_all(proj.path().join(dir)).unwrap();
        fs::write(proj.path().join(dir).join("x"), "x\n").unwrap();
    }
    fs::write(proj.path().join("sub/target/CACHEDIR.TAG"), "").unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    assert!(!file(&ws, "target").exists());
    assert!(!file(&ws, "sub/target").exists());

    fs::write(file(&ws, "src/target/x"), "edited\n").unwrap();
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("src/target/x")), "edited\n");
    assert_eq!(read(proj.path().join("target/x")), "x\n");
}

/// Create `rel` (and its parents) below `root`.
fn put(root: &Path, rel: &str, data: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

#[test]
fn dependency_and_cache_folders_are_not_copied_or_merged() {
    let heavy = [
        "node_modules/p/i.js",
        "packages/a/node_modules/p/i.js",
        "env/lib/site.py",
        "app/.next/cache",
        "src/__pycache__/m.pyc",
        "anycache/blob",
    ];
    let proj = project(&[("f.txt", "base\n")]);
    put(proj.path(), "env/pyvenv.cfg", "");
    put(proj.path(), "anycache/CACHEDIR.TAG", "");
    put(proj.path(), "build/keep.txt", "may be source\n");
    for rel in heavy {
        put(proj.path(), rel, "root\n");
    }
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    assert!(file(&ws, "build/keep.txt").exists());
    for rel in heavy {
        let copied = fs::canonicalize(file(&ws, rel)).is_ok_and(|p| p.starts_with(&ws.path));
        assert!(!copied, "{rel} was copied");
        assert!(!file(&ws, ".shadow-baseline").join(rel).exists());
    }

    // A workspace may install its own; that stays in the workspace.
    put(Path::new(&ws.path), "env/pyvenv.cfg", "");
    put(Path::new(&ws.path), "env/lib/site.py", "ws\n");
    // A symlink, or a junction on Windows.
    let link = file(&ws, "node_modules/p");
    let _ = fs::remove_file(&link).or_else(|_| fs::remove_dir(&link));
    put(Path::new(&ws.path), "node_modules/p/i.js", "ws\n");
    fs::write(file(&ws, "f.txt"), "ws\n").unwrap();
    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert_eq!(report.written, ["f.txt"]);
    for rel in heavy {
        assert_eq!(read(proj.path().join(rel)), "root\n");
    }
}

#[test]
fn folders_that_stop_being_tracked_are_not_deleted_or_overwritten() {
    // `marked` says where the folder turns into build output after branching.
    for marked in ["root", "workspace"] {
        let proj = project(&[("f.txt", "base\n")]);
        put(proj.path(), "target/x", "base\n");
        put(proj.path(), "target/y", "base\n");
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        assert!(file(&ws, "target/x").exists());

        let side = match marked {
            "root" => proj.path(),
            _ => Path::new(&ws.path),
        };
        put(side, "target/CACHEDIR.TAG", "");
        fs::write(file(&ws, "target/x"), "ws\n").unwrap();
        fs::remove_file(file(&ws, "target/y")).unwrap();
        fs::write(file(&ws, "f.txt"), "ws\n").unwrap();

        let result = conflicts::promote(&engine, "dev", false);
        if marked == "root" {
            // Changed in the workspace, so leaving it out quietly would lose the work.
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("target/x, target/y"), "{err}");
            assert_eq!(read(proj.path().join("f.txt")), "base\n");
        } else {
            let report = result.unwrap();
            assert!(report.clean);
            assert_eq!(report.written, ["f.txt"]);
            assert!(report.deleted.is_empty());
        }
        assert_eq!(read(proj.path().join("target/x")), "base\n");
        assert_eq!(read(proj.path().join("target/y")), "base\n");
    }
}

#[test]
fn exec_does_not_give_each_workspace_its_own_npm_cache() {
    let proj = project(&[("f.txt", "base\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(proj.path(), &["exec", "dev", "--", "env"])
        .env("npm_config_cache", "/shared/npm")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("npm_config_cache=/shared/npm\n"));
}

#[test]
fn checkpoints_can_be_restored_and_the_restore_undone() {
    let proj = project(&[("f.txt", "base\n"), ("gone.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let dir = Path::new(&ws.path);

    fs::write(file(&ws, "f.txt"), "one\n").unwrap();
    fs::write(file(&ws, "new.txt"), "one\n").unwrap();
    let one = engine.commit(dir, "one").unwrap();

    fs::write(file(&ws, "f.txt"), "two\n").unwrap();
    fs::remove_file(file(&ws, "new.txt")).unwrap();
    fs::remove_file(file(&ws, "gone.txt")).unwrap();
    fs::write(file(&ws, "later.txt"), "two\n").unwrap();

    engine
        .restore(&format!("{:.8}", one.id.to_string()))
        .unwrap();
    assert_eq!(read(file(&ws, "f.txt")), "one\n");
    assert_eq!(read(file(&ws, "new.txt")), "one\n");
    assert_eq!(read(file(&ws, "gone.txt")), "base\n");
    assert!(!file(&ws, "later.txt").exists());

    // The uncommitted state from before the restore is not lost.
    engine.undo().unwrap();
    assert_eq!(read(file(&ws, "f.txt")), "two\n");
    assert_eq!(read(file(&ws, "later.txt")), "two\n");
    assert!(!file(&ws, "new.txt").exists());
    assert!(!file(&ws, "gone.txt").exists());

    // Checkpoints are not project files.
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert!(!proj.path().join(".shadow-checkpoints").exists());
    assert!(engine.restore(&one.id.to_string()).is_err());
}

#[test]
fn a_checkpoint_stores_only_the_changed_files_and_restores_the_rest() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let dir = Path::new(&ws.path);
    fs::write(file(&ws, "a.txt"), "edited\n").unwrap();
    let one = engine.commit(dir, "one").unwrap();

    let saved = dir
        .join(".shadow-checkpoints")
        .join(one.id.to_string())
        .join("files");
    let names: Vec<_> = fs::read_dir(saved)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["a.txt"]);

    // b.txt and c.txt were unchanged in the checkpoint, so it has no copy of them.
    fs::write(file(&ws, "a.txt"), "later\n").unwrap();
    fs::write(file(&ws, "b.txt"), "later\n").unwrap();
    fs::remove_file(file(&ws, "c.txt")).unwrap();
    engine.restore(&one.id.to_string()).unwrap();
    assert_eq!(read(file(&ws, "a.txt")), "edited\n");
    assert_eq!(read(file(&ws, "b.txt")), "b\n");
    assert_eq!(read(file(&ws, "c.txt")), "c\n");
}

#[test]
fn restore_brings_back_files_ignored_since_the_checkpoint() {
    for (rel, cause, text) in [
        ("b.txt", ".shadowignore", "b.txt\n"),
        ("target/notes.md", "Cargo.toml", "[package]\n"),
    ] {
        let proj = project(&[("a.txt", "a\n")]);
        fs::create_dir_all(proj.path().join("target")).unwrap();
        fs::write(proj.path().join(rel), "base\n").unwrap();
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        let one = engine.commit(Path::new(&ws.path), "one").unwrap();

        fs::write(file(&ws, cause), text).unwrap();
        fs::remove_file(file(&ws, rel)).unwrap();
        engine.restore(&one.id.to_string()).unwrap();
        assert_eq!(read(file(&ws, rel)), "base\n");
        assert!(!file(&ws, cause).exists());
    }
}

#[test]
fn restore_works_after_an_undone_sync_that_ran_with_new_ignore_rules() {
    for (rel, cause, text) in [
        ("b.txt", ".shadowignore", "b.txt\n"),
        ("target/notes.md", "Cargo.toml", "[package]\n"),
    ] {
        let proj = project(&[("a.txt", "a\n")]);
        fs::create_dir_all(proj.path().join("target")).unwrap();
        fs::write(proj.path().join(rel), "base\n").unwrap();
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        let recorded = read(file(&ws, ".shadow-baseline.json"));
        let one = engine.commit(Path::new(&ws.path), "one").unwrap();

        fs::write(file(&ws, cause), text).unwrap();
        fs::write(proj.path().join("a.txt"), "project\n").unwrap();
        conflicts::sync(&engine, "dev").unwrap();
        assert_eq!(read(file(&ws, "a.txt")), "project\n");
        engine.undo().unwrap();
        fs::remove_file(file(&ws, rel)).unwrap();
        engine.restore(&one.id.to_string()).unwrap();
        assert_eq!(read(file(&ws, rel)), "base\n");
        assert_eq!(read(file(&ws, "a.txt")), "a\n");
        assert_eq!(read(file(&ws, ".shadow-baseline.json")), recorded);
    }
}

#[test]
fn undo_commit_removes_only_the_checkpoint() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "edited\n").unwrap();
    engine.commit(Path::new(&ws.path), "one").unwrap();

    engine.undo().unwrap();
    assert!(engine.commits().unwrap().is_empty());
    assert_eq!(read(file(&ws, "f.txt")), "edited\n");
    assert!(
        engine.undo().is_err(),
        "only the latest operation is undone"
    );
}

#[test]
fn undo_drop_and_new_bring_the_workspace_back() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let child = engine.create("child", Some("dev")).unwrap();
    fs::write(file(&ws, "f.txt"), "edited\n").unwrap();

    engine.drop("dev").unwrap();
    assert!(!Path::new(&ws.path).exists());
    engine.undo().unwrap();
    assert_eq!(
        read(file(&engine.find("dev").unwrap(), "f.txt")),
        "edited\n"
    );
    assert_eq!(engine.find("child").unwrap().parent_id, child.parent_id);

    // Undoing `new` drops the untouched workspace; undo again returns it.
    engine.create("fresh", None).unwrap();
    engine.undo().unwrap();
    assert!(engine.find("fresh").is_err());
    engine.undo().unwrap();
    assert!(engine.find("fresh").is_ok());
}

#[test]
fn undo_of_new_refuses_a_workspace_with_work_in_it() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "work\n").unwrap();
    let err = engine.undo().unwrap_err().to_string();
    assert!(err.contains("shadow drop dev"), "{err}");
    assert_eq!(read(file(&ws, "f.txt")), "work\n");
}

#[test]
fn git_finds_no_repository_in_a_workspace() {
    let proj = project(&[("f.txt", "base\n")]);
    let git = |dir: &Path, args: &[&str]| {
        Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(git(proj.path(), &["init", "-q"]).status.success());
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    assert!(
        !git(Path::new(&ws.path), &["rev-parse", "--git-dir"])
            .status
            .success()
    );
    assert!(
        engine
            .workspace_manifest(&ws)
            .unwrap()
            .keys()
            .all(|k| !k.starts_with(".git"))
    );
}

#[test]
fn git_add_all_skips_the_engine_folders() {
    let proj = project(&[("f.txt", "base\n")]);
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(proj.path())
            .args(args)
            .output()
            .unwrap()
    };
    assert!(git(&["init", "-q"]).status.success());
    Engine::open(proj.path())
        .unwrap()
        .create("dev", None)
        .unwrap();
    assert!(git(&["add", "-A"]).status.success());
    let staged = git(&["diff", "--cached", "--name-only"]);
    assert_eq!(String::from_utf8_lossy(&staged.stdout).trim(), "f.txt");
}

#[test]
fn undo_merge_restores_the_root_and_the_workspace() {
    let proj = project(&[("f.txt", "base\n"), ("gone.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "ws\n").unwrap();
    fs::write(file(&ws, "new.txt"), "ws\n").unwrap();
    fs::remove_file(file(&ws, "gone.txt")).unwrap();
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);

    // Never throw away edits made after the merge.
    fs::write(proj.path().join("f.txt"), "newer\n").unwrap();
    assert!(engine.undo().is_err());
    assert_eq!(read(proj.path().join("f.txt")), "newer\n");
    assert!(!proj.path().join("gone.txt").exists());

    fs::write(proj.path().join("f.txt"), "ws\n").unwrap();
    engine.undo().unwrap();
    assert_eq!(read(proj.path().join("f.txt")), "base\n");
    assert_eq!(read(proj.path().join("gone.txt")), "base\n");
    assert!(!proj.path().join("new.txt").exists());

    // The workspace is usable again: merging it has the same result.
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("f.txt")), "ws\n");
}

#[test]
#[cfg(windows)]
fn installed_packages_are_linked_on_windows() {
    let proj = project(&[("package.json", "{}")]);
    let root = proj.path();
    put(root, "node_modules/one/cli.js", "one\n");
    put(root, "node_modules/@scope/two/i.js", "two\n");
    put(root, "node_modules/.bin/one.cmd", "@echo one\r\n");
    put(root, "packages/a/i.js", "root\n");
    junction::create(root.join("packages/a"), root.join("node_modules/a")).unwrap();

    let engine = Engine::open(root).unwrap();
    let ws = engine.create("dev", None).unwrap();
    for rel in ["node_modules/one", "node_modules/@scope/two"] {
        assert!(junction::exists(file(&ws, rel)).unwrap(), "{rel}");
    }
    assert_eq!(read(file(&ws, "node_modules/one/cli.js")), "one\n");
    assert!(file(&ws, "node_modules/.bin/one.cmd").is_file());

    // The monorepo's own package is the workspace's version.
    fs::write(file(&ws, "packages/a/i.js"), "ws\n").unwrap();
    assert_eq!(read(file(&ws, "node_modules/a/i.js")), "ws\n");
    assert_eq!(read(root.join("node_modules/a/i.js")), "root\n");

    // Deleting a workspace for good must not empty the linked packages.
    engine.drop("dev").unwrap();
    let other = engine.create("other", None).unwrap();
    fs::remove_dir_all(file(&other, "node_modules")).unwrap();
    assert_eq!(read(root.join("node_modules/one/cli.js")), "one\n");
    assert_eq!(read(root.join("node_modules/@scope/two/i.js")), "two\n");
    assert_eq!(read(root.join("packages/a/i.js")), "root\n");
}

/// Windows does not move or replace what another program has open.
#[test]
#[cfg(windows)]
fn files_in_use_stop_a_merge_before_it_starts() {
    use std::os::windows::fs::OpenOptionsExt;
    let open = |path: PathBuf| fs::File::options().read(true).share_mode(3).open(path);
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "a.txt"), "ws\n").unwrap();
    fs::write(file(&ws, "b.txt"), "ws\n").unwrap();

    for busy in [proj.path().join("b.txt"), file(&ws, "a.txt")] {
        let held = open(busy).unwrap();
        let err = conflicts::promote(&engine, "dev", false).unwrap_err();
        assert!(format!("{err:#}").contains("in use"), "{err:#}");
        assert_eq!(read(proj.path().join("a.txt")), "a\n");
        assert_eq!(read(proj.path().join("b.txt")), "b\n");
        assert!(file(&ws, "a.txt").exists());
        drop(held);
    }
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("a.txt")), "ws\n");
}

#[test]
#[cfg(windows)]
fn merging_works_from_inside_the_workspace_and_over_read_only_files() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    drop(engine);
    fs::write(file(&ws, "a.txt"), "ws\n").unwrap();
    for path in [proj.path().join("a.txt"), file(&ws, "a.txt")] {
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();
    }
    let run = |dir: &Path, args: &[&str]| assert!(shadow(dir, args).status().unwrap().success());
    run(Path::new(&ws.path), &["merge", "dev"]);
    assert_eq!(read(proj.path().join("a.txt")), "ws\n");
    run(proj.path(), &["undo"]);
    assert_eq!(read(proj.path().join("a.txt")), "a\n");
    run(proj.path(), &["drop", "dev"]);
    run(proj.path(), &["new", "other"]);
}

/// Windows ignores case, so `F.txt` and `f.txt` are the same file there.
#[test]
#[cfg(windows)]
fn letter_case_never_overwrites_another_file() {
    let proj = project(&[("Old.txt", "old\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let names = || {
        fs::read_dir(proj.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".txt"))
            .collect::<Vec<_>>()
    };

    // A rename that only changes case is merged and undone.
    fs::rename(file(&ws, "Old.txt"), file(&ws, "old.txt")).unwrap();
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(names(), ["old.txt"]);
    engine.undo().unwrap();
    assert_eq!(names(), ["Old.txt"]);

    // A new file that only differs in case from one added to the project.
    fs::write(file(&ws, "readme.txt"), "ws\n").unwrap();
    fs::write(proj.path().join("README.txt"), "root\n").unwrap();
    assert!(conflicts::promote(&engine, "dev", false).is_err());
    assert_eq!(read(proj.path().join("README.txt")), "root\n");
}

#[test]
#[cfg(windows)]
fn exec_runs_cmd_files() {
    let proj = project(&[(
        "tool.cmd",
        "@echo %1> %SHADOW_WORKSPACE%.txt\r\n@exit /b 3\r\n",
    )]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    drop(engine);
    for (name, path) in [("./tool", ""), ("tool", ws.path.as_str())] {
        let status = shadow(
            proj.path(),
            &["exec", "dev", "--", name, "two words & more"],
        )
        .env("PATH", path)
        .status()
        .unwrap();
        assert_eq!(status.code(), Some(3), "{name}");
        assert_eq!(read(file(&ws, "dev.txt")).trim(), "\"two words & more\"");
        fs::remove_file(file(&ws, "dev.txt")).unwrap();
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn chmod(path: impl AsRef<Path>, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: impl AsRef<Path>) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn merging_keeps_permissions() {
        let proj = project(&[("run.sh", "1\n2\n3\n"), ("secret", "s\n"), ("tool", "t\n")]);
        chmod(proj.path().join("run.sh"), 0o755);
        chmod(proj.path().join("secret"), 0o600);
        chmod(proj.path().join("tool"), 0o644);
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        assert_eq!(mode(file(&ws, "run.sh")), 0o755);

        // Edited on both sides, edited, only made executable, and added.
        fs::write(file(&ws, "run.sh"), "ws\n2\n3\n").unwrap();
        fs::write(proj.path().join("run.sh"), "1\n2\nroot\n").unwrap();
        fs::write(file(&ws, "secret"), "changed\n").unwrap();
        chmod(file(&ws, "tool"), 0o755);
        fs::write(file(&ws, "added.sh"), "a\n").unwrap();
        chmod(file(&ws, "added.sh"), 0o755);

        assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
        assert_eq!(read(proj.path().join("run.sh")), "ws\n2\nroot\n");
        assert_eq!(mode(proj.path().join("run.sh")), 0o755);
        assert_eq!(mode(proj.path().join("secret")), 0o600);
        assert_eq!(mode(proj.path().join("tool")), 0o755);
        assert_eq!(mode(proj.path().join("added.sh")), 0o755);

        engine.undo().unwrap();
        assert_eq!(mode(proj.path().join("tool")), 0o644);
    }

    #[test]
    fn symlinks_are_copied_merged_and_undone() {
        let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
        symlink("a.txt", proj.path().join("link")).unwrap();
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        assert_eq!(
            fs::read_link(file(&ws, "link")).unwrap(),
            Path::new("a.txt")
        );

        fs::remove_file(file(&ws, "link")).unwrap();
        symlink("b.txt", file(&ws, "link")).unwrap();
        fs::create_dir(file(&ws, "sub")).unwrap();
        symlink("../a.txt", file(&ws, "sub/up")).unwrap();
        assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
        assert_eq!(read(proj.path().join("link")), "b\n");
        assert_eq!(read(proj.path().join("sub/up")), "a\n");
        assert_eq!(read(proj.path().join("a.txt")), "a\n");

        engine.undo().unwrap();
        assert_eq!(read(proj.path().join("link")), "a\n");
        assert!(proj.path().join("sub/up").symlink_metadata().is_err());
    }

    #[test]
    fn installed_packages_are_linked_one_by_one() {
        let proj = project(&[("package.json", "{}")]);
        let root = proj.path().canonicalize().unwrap();
        put(&root, "node_modules/one/cli.js", "one\n");
        put(&root, "node_modules/@scope/two/i.js", "two\n");
        put(&root, "node_modules/.package-lock.json", "{}");
        put(&root, "packages/a/i.js", "root\n");
        put(&root, "packages/a/node_modules/nested/i.js", "nested\n");
        fs::create_dir(root.join("node_modules/.bin")).unwrap();
        symlink("../one/cli.js", root.join("node_modules/.bin/one")).unwrap();
        symlink("../packages/a", root.join("node_modules/a")).unwrap();
        symlink("nowhere", root.join("node_modules/broken")).unwrap();

        let engine = Engine::open(&root).unwrap();
        let ws = engine.create("dev", None).unwrap();
        let real = |rel: &str| fs::canonicalize(file(&ws, rel)).unwrap();
        for rel in ["node_modules/one", "node_modules/@scope/two"] {
            assert_eq!(real(rel), root.join(rel));
        }
        assert_eq!(
            real("node_modules/.bin/one"),
            root.join("node_modules/one/cli.js")
        );
        assert_eq!(
            read(file(&ws, "packages/a/node_modules/nested/i.js")),
            "nested\n"
        );
        assert!(!file(&ws, "node_modules/.package-lock.json").exists());

        // The monorepo's own package is the workspace's version.
        fs::write(file(&ws, "packages/a/i.js"), "ws\n").unwrap();
        assert_eq!(read(file(&ws, "node_modules/a/i.js")), "ws\n");
        assert_eq!(read(root.join("node_modules/a/i.js")), "root\n");

        // What `npm ci` does first, then deleting the workspace for good.
        fs::remove_dir_all(file(&ws, "node_modules")).unwrap();
        let stacked = engine.create("stacked", Some("dev")).unwrap();
        assert_eq!(read(file(&stacked, "node_modules/one/cli.js")), "one\n");
        let report = conflicts::promote(&engine, "dev", false).unwrap();
        assert_eq!(report.written, ["packages/a/i.js"]);
        engine.drop("stacked").unwrap();
        engine.create("other", None).unwrap();
        assert_eq!(read(root.join("node_modules/one/cli.js")), "one\n");
        assert_eq!(read(root.join("node_modules/@scope/two/i.js")), "two\n");
        assert_eq!(
            read(root.join("packages/a/node_modules/nested/i.js")),
            "nested\n"
        );
    }

    #[test]
    fn links_out_of_the_project_are_copied_but_never_merged() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("data"), "data\n").unwrap();
        let proj = project(&[("a.txt", "a\n")]);
        symlink(outside.path(), proj.path().join("dataset")).unwrap();
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        assert_eq!(read(file(&ws, "dataset/data")), "data\n");

        fs::remove_file(file(&ws, "dataset")).unwrap();
        symlink("/etc/passwd", file(&ws, "leak")).unwrap();
        assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
        assert!(proj.path().join("leak").symlink_metadata().is_err());
        assert_eq!(read(proj.path().join("dataset/data")), "data\n");
    }

    #[test]
    fn workspaces_from_older_versions_still_merge() {
        let proj = project(&[("run.sh", "x\n"), ("f.txt", "x\n")]);
        chmod(proj.path().join("run.sh"), 0o755);
        let engine = Engine::open(proj.path()).unwrap();
        let ws = engine.create("dev", None).unwrap();
        // Older baselines do not say what kind of file an entry is.
        let path = file(&ws, ".shadow-baseline.json");
        let mut json: serde_json::Value = serde_json::from_str(&read(&path)).unwrap();
        for entry in json.as_object_mut().unwrap().values_mut() {
            entry.as_object_mut().unwrap().remove("kind").unwrap();
        }
        fs::write(&path, json.to_string()).unwrap();

        fs::write(file(&ws, "f.txt"), "y\n").unwrap();
        assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
        assert_eq!(mode(proj.path().join("run.sh")), 0o755);
        assert_eq!(read(proj.path().join("f.txt")), "y\n");
    }
}

#[test]
fn undo_of_merge_out_works_until_the_new_workspace_is_edited() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    let beta = engine.create("beta", None).unwrap();
    fs::write(file(&alpha, "a.txt"), "a1\n").unwrap();
    fs::write(file(&beta, "b.txt"), "b1\n").unwrap();

    conflicts::integrate(&engine, "alpha", "beta", "out", false).unwrap();
    engine.undo().unwrap();
    assert!(engine.find("out").is_err());

    conflicts::integrate(&engine, "alpha", "beta", "out", false).unwrap();
    let out = engine.find("out").unwrap();
    fs::write(file(&out, "a.txt"), "more\n").unwrap();
    let err = engine.undo().unwrap_err().to_string();
    assert!(err.contains("shadow drop out"), "{err}");
}

#[test]
fn failed_new_leaves_no_workspace_folder_behind() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let parent = engine.create("a", None).unwrap();
    fs::remove_dir_all(&parent.path).unwrap();

    assert!(engine.create("b", Some("a")).is_err());
    let left: Vec<_> = fs::read_dir(proj.path().join(".shadow-workspaces"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Merge `dev` after `ws_edit` and `root_edit` were applied to a copy of `base`.
fn merged_after(base: &str, ws_edit: &str, root_edit: &str) -> (tempfile::TempDir, bool) {
    let proj = project(&[("f.txt", base)]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), ws_edit).unwrap();
    fs::write(proj.path().join("f.txt"), root_edit).unwrap();
    let clean = conflicts::promote(&engine, "dev", false).unwrap().clean;
    (proj, clean)
}

#[test]
fn merging_ignores_line_endings_and_keeps_the_projects() {
    let crlf = "a\r\nb\r\nc\r\nd\r\ne\r\n";
    // Both sides were rewritten with LF, with edits in different places.
    let (proj, clean) = merged_after(crlf, "A\nb\nc\nd\ne\n", "a\nb\nc\nd\nE\n");
    assert!(clean);
    assert_eq!(read(proj.path().join("f.txt")), "A\nb\nc\nd\nE\n");

    // Only the workspace changed its endings; the project's edit and style stay.
    let (proj, clean) = merged_after(crlf, "a\nb\nc\nd\ne\n", "a\r\nb\r\nc\r\nd\r\nE\r\n");
    assert!(clean);
    assert_eq!(read(proj.path().join("f.txt")), "a\r\nb\r\nc\r\nd\r\nE\r\n");

    // Only the project changed its endings; the workspace's edit is merged in.
    let (proj, clean) = merged_after(crlf, "A\r\nb\r\nc\r\nd\r\ne\r\n", "a\nb\nc\nd\ne\n");
    assert!(clean);
    assert_eq!(read(proj.path().join("f.txt")), "A\nb\nc\nd\ne\n");

    // A file with mixed endings is never rewritten.
    let mixed = "a\r\nb\nc\r\nd\ne\r\n";
    let (proj, clean) = merged_after(crlf, "A\nb\nc\nd\ne\n", mixed);
    assert!(!clean);
    assert_eq!(read(proj.path().join("f.txt")), mixed);
}

#[test]
fn a_merge_that_fails_or_is_killed_half_way_can_be_undone() {
    let proj = project(&[("a.txt", "base\n"), ("b.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let both = ["a.txt".to_string(), "b.txt".to_string()];
    let (a, b) = (proj.path().join("a.txt"), proj.path().join("b.txt"));

    // b.txt is not staged, so applying fails after a.txt was replaced.
    fs::write(engine.reset_staging("dev").unwrap().join("a.txt"), "new\n").unwrap();
    let op = uuid::Uuid::new_v4();
    assert!(
        engine
            .promote_staged(op, &ws, &staged(&engine, &both), &Default::default())
            .is_err()
    );
    assert_eq!(read(&a), "base\n");
    assert!(Path::new(&ws.path).exists() && engine.find("dev").is_ok());
    assert!(engine.db().operations().unwrap().iter().all(|o| o.id != op));
    // The rollback works from a copy, so the backup is still there to try again.
    assert!(
        proj.path()
            .join(format!(".shadow/undo/{op}/root/a.txt"))
            .exists()
    );

    // A merge killed after n of its steps looks like the finished one with the later steps missing.
    for step in [
        "a file not renamed yet",
        "workspace not set aside",
        "workspace record not updated",
        "undo killed after one file",
    ] {
        for name in ["a.txt", "b.txt"] {
            fs::write(file(&ws, name), "ws\n").unwrap();
        }
        assert!(
            conflicts::promote(&engine, "dev", false).unwrap().clean,
            "{step}"
        );
        let op = engine.db().operations().unwrap().pop().unwrap().id;
        let aside = proj.path().join(format!(".shadow/undo/{op}/workspace"));
        match step {
            "a file not renamed yet" => fs::write(&b, "base\n").unwrap(),
            "undo killed after one file" => {
                fs::copy(
                    proj.path().join(format!(".shadow/undo/{op}/root/a.txt")),
                    &a,
                )
                .unwrap();
            }
            "workspace not set aside" => {
                fs::rename(&aside, &ws.path).unwrap();
                engine.db().put_workspace(&ws).unwrap();
            }
            _ => engine.db().put_workspace(&ws).unwrap(),
        }
        engine.undo().unwrap_or_else(|e| panic!("{step}: {e:#}"));
        assert_eq!(
            (read(&a), read(&b)),
            ("base\n".into(), "base\n".into()),
            "{step}"
        );
        assert!(
            Path::new(&ws.path).exists() && engine.find("dev").is_ok(),
            "{step}"
        );
    }
}

#[test]
fn a_file_saved_while_merging_is_not_overwritten() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let path = proj.path().join("f.txt");
    let seen = shadow::engine::snapshot::entry(&path, "f.txt").unwrap();

    fs::write(
        engine.reset_staging("dev").unwrap().join("f.txt"),
        "merged\n",
    )
    .unwrap();
    fs::write(&path, "saved meanwhile\n").unwrap();
    let writes = ["f.txt".to_string()];
    let seen = [("f.txt".to_string(), seen)].into();
    let err = engine
        .promote_staged(uuid::Uuid::new_v4(), &ws, &staged(&engine, &writes), &seen)
        .unwrap_err();
    assert!(
        err.to_string().contains("changed in the project"),
        "{err:#}"
    );
    assert_eq!(read(&path), "saved meanwhile\n");
    assert!(Path::new(&ws.path).exists() && engine.find("dev").is_ok());
}

#[test]
fn merges_of_other_workspaces_leave_staged_conflicts_alone() {
    let (proj, engine, _) = conflicted();
    let staged = engine.staging_dir("dev").join("f.txt");
    let partial = format!("partial\n{}", read(&staged));
    fs::write(&staged, &partial).unwrap();

    let other = engine.create("other", None).unwrap();
    fs::write(file(&other, "h.txt"), "h\n").unwrap();
    assert!(conflicts::promote(&engine, "other", false).unwrap().clean);

    assert_eq!(read(&staged), partial);
    assert!(engine.conflicts_json_path("dev").exists());
    assert!(!engine.conflicts_json_path("other").exists());
    assert_eq!(read(proj.path().join("f.txt")), "theirs\n");
}

#[test]
fn a_killed_merge_is_rolled_back_by_the_next_command() {
    let proj = project(&[("a.txt", "base\n"), ("b.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    for name in ["a.txt", "b.txt"] {
        fs::write(file(&ws, name), "ws\n").unwrap();
    }
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);

    // As if killed before the last file was replaced.
    let op = engine.db().operations().unwrap().pop().unwrap().id;
    let kept = proj.path().join(format!(".shadow/undo/{op}"));
    fs::write(kept.join("unfinished"), "").unwrap();
    fs::write(proj.path().join("b.txt"), "base\n").unwrap();
    drop(engine);

    let engine = Engine::open(proj.path()).unwrap();
    assert_eq!(engine.recovered(), Some("dev"));
    assert_eq!(read(proj.path().join("a.txt")), "base\n");
    assert_eq!(read(file(&ws, "a.txt")), "ws\n");
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("b.txt")), "ws\n");
}

#[test]
fn a_workspace_in_use_is_neither_merged_nor_dropped() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let busy = engine.hold(&ws).unwrap();
    for err in [
        conflicts::promote(&engine, "dev", false).unwrap_err(),
        engine.drop("dev").unwrap_err(),
    ] {
        assert!(err.to_string().contains("in use"), "{err}");
    }
    assert!(Path::new(&ws.path).exists());
    drop(busy);
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
}

#[test]
fn json_output_can_be_read_by_tools() {
    let proj = project(&[("a.txt", "a\n"), ("AGENTS.md", "mine\n")]);
    let json = |args: &[&str], code: i32| -> serde_json::Value {
        let out = shadow(proj.path(), args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let init = || {
        shadow(proj.path(), &["init", "--agents"]).output().unwrap();
        read(proj.path().join("AGENTS.md"))
    };
    let agents = init();
    assert!(agents.starts_with("mine\n\n<!-- shadow:start -->"));
    assert_eq!(
        agents,
        init(),
        "a second init must not add the section again"
    );

    let ws = json(&["new", "dev", "--json"], 0);
    let edited = Path::new(ws["path"].as_str().unwrap()).join("a.txt");
    fs::write(&edited, "ws\n").unwrap();
    assert_eq!(json(&["status", "--json"], 0)[0]["changed_files"], 1);
    assert_eq!(json(&["diff", "dev", "--json"], 0)[0]["change"], "modified");
    assert!(json(&["log", "--json"], 0).as_array().unwrap().is_empty());

    fs::write(proj.path().join("a.txt"), "root\n").unwrap();
    let report = json(&["merge", "dev", "--json"], 1);
    assert_eq!(report["merged"], false);
    let staged = report["conflicts"][0]["staged_path"].as_str().unwrap();
    fs::write(staged, "both\n").unwrap();
    assert_eq!(json(&["merge", "dev", "--json"], 0)["merged"], true);
    assert_eq!(read(proj.path().join("a.txt")), "both\n");
}

#[test]
fn an_unreadable_workspace_is_not_shown_as_unchanged() {
    let proj = project(&[("a.txt", "a\n")]);
    let ws = Engine::open(proj.path())
        .unwrap()
        .create("dev", None)
        .unwrap();
    fs::write(file(&ws, ".shadow-baseline.json"), "junk").unwrap();
    let out = shadow(proj.path(), &["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("unreadable"));
}

#[test]
fn a_moved_project_keeps_its_workspaces() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    fs::create_dir(&proj).unwrap();
    fs::write(proj.join("f.txt"), "base\n").unwrap();
    let engine = Engine::open(&proj).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "edited\n").unwrap();
    drop(engine);
    let moved = tmp.path().join("moved");
    fs::rename(&proj, &moved).unwrap();

    let engine = Engine::open(&moved).unwrap();
    assert_eq!(engine.reconcile().unwrap(), 0);
    assert!(engine.find("dev").is_ok());
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(moved.join("f.txt")), "edited\n");
}

#[test]
fn undo_of_drop_works_after_the_project_moved() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    fs::create_dir(&proj).unwrap();
    fs::write(proj.join("f.txt"), "base\n").unwrap();
    let engine = Engine::open(&proj).unwrap();
    engine.create("dev", None).unwrap();
    engine.drop("dev").unwrap();
    drop(engine);
    let moved = tmp.path().join("moved");
    fs::rename(&proj, &moved).unwrap();

    let engine = Engine::open(&moved).unwrap();
    engine.undo().unwrap();
    let ws = engine.find("dev").unwrap();
    assert!(Path::new(&ws.path).join("f.txt").exists());
}

#[test]
#[cfg(windows)]
fn a_locked_undo_file_does_not_block_a_new_workspace() {
    use std::os::windows::fs::OpenOptionsExt;
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    engine.create("x", None).unwrap();
    engine.drop("x").unwrap();
    let op = fs::read_dir(proj.path().join(".shadow/undo"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // Share read only: the cleanup cannot delete the folder.
    let _held = fs::File::options()
        .read(true)
        .share_mode(1)
        .open(op.join("workspace").join("f.txt"))
        .unwrap();
    engine.create("y", None).unwrap();
}

#[test]
fn a_killed_new_is_cleaned_up_on_open_and_a_normal_new_leaves_no_marker() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    engine.create("ok", None).unwrap();
    let creating = proj.path().join(".shadow/creating");
    assert!(fs::read_dir(&creating).unwrap().next().is_none());
    drop(engine);

    let workspaces = proj.path().join(".shadow-workspaces");
    let killed = workspaces.join("x_1");
    fs::create_dir_all(&killed).unwrap();
    fs::write(killed.join("f.txt"), "partial\n").unwrap();
    fs::write(creating.join("x_1"), "").unwrap();
    let other = workspaces.join("y_2");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("f.txt"), "kept\n").unwrap();

    let _engine = Engine::open(proj.path()).unwrap();
    assert!(!killed.exists());
    assert!(other.exists());
    assert!(!creating.join("x_1").exists());
}

#[test]
fn only_the_latest_operation_keeps_its_undo_data() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    for name in ["a", "b", "c"] {
        engine.create(name, None).unwrap();
    }
    let ops = engine.db().operations().unwrap();
    let with_undo: Vec<_> = ops.iter().filter(|op| op.undo.is_some()).collect();
    assert_eq!(with_undo.len(), 1);
    assert_eq!(
        with_undo[0].details.as_deref(),
        Some("created workspace 'c'")
    );
}

#[test]
fn drop_sets_aside_staged_conflicts_and_undo_brings_them_back() {
    let (_proj, engine, _ws) = conflicted();
    fs::write(engine.staging_dir("dev").join("f.txt"), "edited\n").unwrap();
    engine.drop("dev").unwrap();
    assert!(!engine.staging_dir("dev").exists());
    assert!(!engine.conflicts_json_path("dev").exists());

    engine.undo().unwrap();
    assert_eq!(read(engine.staging_dir("dev").join("f.txt")), "edited\n");
    assert!(engine.conflicts_json_path("dev").exists());
}

#[test]
fn restored_file_gets_a_recent_modified_time() {
    let proj = project(&[]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let ws_path = Path::new(&ws.path).to_path_buf();
    let file = ws_path.join("f.txt");
    fs::write(&file, "v1").unwrap();
    let year_2001 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(978_307_200);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(year_2001)
        .unwrap();
    let first = engine.commit(&ws_path, "one").unwrap();
    fs::write(&file, "v2").unwrap();
    engine.commit(&ws_path, "two").unwrap();

    engine.restore(&first.id.to_string()).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "v1");
    let age = std::time::SystemTime::now()
        .duration_since(fs::metadata(&file).unwrap().modified().unwrap())
        .unwrap();
    assert!(age < std::time::Duration::from_secs(600), "{age:?}");
}

#[test]
fn undo_finds_the_newest_work_even_after_the_clock_went_back() {
    use shadow::storage::models::OperationLog;
    let proj = project(&[]);
    let engine = Engine::open(proj.path()).unwrap();
    engine
        .db()
        .put_operation(&OperationLog {
            id: uuid::Uuid::new_v4(),
            operation: "future".into(),
            timestamp: chrono::Utc::now() + chrono::Duration::hours(1),
            details: None,
            undo: None,
        })
        .unwrap();
    engine.create("work", None).unwrap();
    engine.drop("work").unwrap();

    engine.undo().unwrap();
    assert!(engine.find("work").is_ok());
}

#[test]
fn drop_waits_for_a_status_that_is_still_reading() {
    let proj = project(&[]);
    let engine = Engine::open(proj.path()).unwrap();
    engine.create("work", None).unwrap();
    let reading = engine.reading_lock().unwrap();

    let (other, start) = (engine, std::time::Instant::now());
    let dropping = std::thread::spawn(move || other.drop("work"));
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop(reading);
    dropping.join().unwrap().unwrap();
    assert!(start.elapsed() >= std::time::Duration::from_millis(280));
}

#[test]
fn drop_does_not_wait_forever_for_a_reader() {
    let proj = project(&[]);
    let engine = Engine::open(proj.path()).unwrap();
    engine.create("work", None).unwrap();
    // As if `shadow diff work | less` were left open.
    let _reading = engine.reading_lock().unwrap();
    let start = std::time::Instant::now();
    engine.drop("work").unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(60));
}

#[test]
fn checkpoints_leave_the_log_with_their_workspace_and_come_back_on_undo() {
    let proj = project(&[("f.txt", "v1")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    engine.commit(Path::new(&ws.path), "first").unwrap();
    assert_eq!(engine.commits().unwrap().len(), 1);

    engine.drop("dev").unwrap();
    assert!(engine.commits().unwrap().is_empty());
    engine.undo().unwrap();
    assert_eq!(engine.commits().unwrap().len(), 1);
}

#[test]
fn a_merged_workspace_loses_its_checkpoints_and_undo_restores_them() {
    let proj = project(&[("f.txt", "v1")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("f.txt"), "v2").unwrap();
    engine.commit(Path::new(&ws.path), "first").unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert!(engine.commits().unwrap().is_empty());
    engine.undo().unwrap();
    assert_eq!(engine.commits().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn a_backslash_in_a_unix_file_name_is_part_of_the_name() {
    let proj = project(&[("a\\b", "x")]);
    let manifest = shadow::engine::snapshot::compute(proj.path()).unwrap();
    assert!(manifest.contains_key("a\\b"));
    assert!(!manifest.contains_key("a/b"));
}

#[cfg(unix)]
#[test]
fn a_non_utf8_file_name_is_copied_into_the_workspace() {
    use std::os::unix::ffi::OsStrExt;
    let proj = tempfile::tempdir().unwrap();
    let name = std::ffi::OsStr::from_bytes(b"bad\xff.txt");
    fs::write(proj.path().join(name), "x").unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    assert_eq!(read(Path::new(&ws.path).join(name)), "x");
}

#[test]
fn cli_parse_errors_exit_1_and_help_exits_0() {
    let bad = Command::new(BIN).arg("--no-such-flag").output().unwrap();
    assert_eq!(bad.status.code(), Some(1));
    let help = Command::new(BIN).arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
}

#[test]
fn status_json_applies_the_same_merged_limit_as_the_table() {
    let proj = project(&[]);
    let engine = Engine::open(proj.path()).unwrap();
    for i in 0..6 {
        let mut ws = engine.create(&format!("m{i}"), None).unwrap();
        ws.status = shadow::storage::models::WorkspaceStatus::Merged;
        engine.db().put_workspace(&ws).unwrap();
    }
    drop(engine);

    let out = shadow(proj.path(), &["status", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 5);
}

#[test]
fn restore_refuses_while_the_workspace_is_in_use() {
    let proj = project(&[("f.txt", "v1")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let first = engine.commit(Path::new(&ws.path), "one").unwrap();
    let busy = engine.hold(&ws).unwrap();

    assert!(engine.restore(&first.id.to_string()).is_err());
    drop(busy);
    assert!(engine.restore(&first.id.to_string()).is_ok());
}

#[test]
fn discover_ignores_a_stray_shadow_folder() {
    let proj = tempfile::tempdir().unwrap();
    let inner = proj.path().join("deep/inner");
    fs::create_dir_all(&inner).unwrap();
    fs::create_dir_all(proj.path().join("deep/.shadow")).unwrap();
    assert_eq!(Engine::discover(&inner), None);

    let real = Engine::open(proj.path()).unwrap();
    drop(real);
    assert!(Engine::discover(&inner).is_some());
}

#[cfg(unix)]
#[test]
fn non_utf8_file_names_are_tracked_and_merged() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let raw = |name: &[u8]| PathBuf::from(OsStr::from_bytes(name));
    let (old, new) = (raw(b"caf\xe9.txt"), raw(b"new\xff.txt"));

    let proj = project(&[("f.txt", "base\n")]);
    fs::write(proj.path().join(&old), "old\n").unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join(&old), "edited\n").unwrap();
    fs::write(Path::new(&ws.path).join(&new), "added\n").unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert_eq!(
        fs::read_to_string(proj.path().join(&old)).unwrap(),
        "edited\n"
    );
    assert_eq!(
        fs::read_to_string(proj.path().join(&new)).unwrap(),
        "added\n"
    );
    assert_eq!(report.written.len(), 2);
}

#[cfg(unix)]
#[test]
fn links_through_a_real_folder_are_tracked_and_merged() {
    let proj = project(&[("x", "x\n")]);
    fs::create_dir_all(proj.path().join("sub")).unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    std::os::unix::fs::symlink("sub/../x", file(&ws, "l")).unwrap();

    conflicts::promote(&engine, "dev", false).unwrap();
    let link = proj.path().join("l");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("sub/../x"));
}

#[cfg(unix)]
#[test]
fn link_through_a_folder_that_is_a_link_outside_is_refused_at_merge() {
    let outside = tempfile::tempdir().unwrap();
    let proj = project(&[("x", "x\n")]);
    std::os::unix::fs::symlink(outside.path(), proj.path().join("a")).unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    // The workspace has a real folder where the project has the link.
    fs::remove_file(file(&ws, "a")).unwrap();
    fs::create_dir(file(&ws, "a")).unwrap();
    std::os::unix::fs::symlink("a/../x", file(&ws, "l")).unwrap();

    let err = format!(
        "{:#}",
        conflicts::promote(&engine, "dev", false).unwrap_err()
    );
    assert!(err.contains("would lead out of"), "{err}");
    assert!(proj.path().join("l").symlink_metadata().is_err());
}

#[cfg(unix)]
#[test]
fn link_through_a_linked_folder_outside_is_not_tracked() {
    let outside = tempfile::tempdir().unwrap();
    let proj = project(&[("x", "x\n")]);
    std::os::unix::fs::symlink(outside.path(), proj.path().join("a")).unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    std::os::unix::fs::symlink("a/secret", file(&ws, "l")).unwrap();

    let changes = shadow::engine::snapshot::workspace_changes(Path::new(&ws.path)).unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    let _ = conflicts::promote(&engine, "dev", false);
    assert!(proj.path().join("l").symlink_metadata().is_err());
}

#[cfg(unix)]
#[test]
fn a_hand_made_key_cannot_hide_a_slash_dots_or_nul() {
    use shadow::merger::merger::sanitize_rel;
    for key in [
        "\u{10FF2E}\u{10FF2E}/x",
        "a\u{10FF2F}b",
        "a\u{10FF00}b",
        "\u{10FF2E}shadow/metadata.redb",
        "\u{10FFC3}\u{10FFA9}",
    ] {
        assert!(sanitize_rel(key).is_err(), "{key:?}");
    }
    assert!(sanitize_rel("caf\u{10FFE9}.txt").is_ok());
}

#[test]
fn merge_dry_run_lists_the_change_and_changes_nothing() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(shadow(proj.path(), &["init"]).status().unwrap().success());
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "b.txt"), "new\n").unwrap();
    let ops = engine.db().operations().unwrap().len();

    let report = conflicts::promote(&engine, "dev", true).unwrap();
    assert!(report.clean && report.dry_run);
    assert_eq!(report.written, ["b.txt"]);
    assert!(!proj.path().join("b.txt").exists());
    assert_eq!(engine.db().operations().unwrap().len(), ops);
    assert!(file(&ws, "b.txt").exists());
    drop(engine); // the CLI below needs the database lock

    let out = shadow(proj.path(), &["merge", "dev", "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("+ b.txt") && text.contains("nothing was changed"),
        "{text}"
    );
    let status = shadow(proj.path(), &["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("dev"));
}

#[test]
fn merge_dry_run_conflict_exits_1_and_leaves_no_trace() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(shadow(proj.path(), &["init"]).status().unwrap().success());
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "a.txt"), "theirs\n").unwrap();
    fs::write(proj.path().join("a.txt"), "ours\n").unwrap();
    drop(engine);

    let out = shadow(proj.path(), &["merge", "dev", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("a.txt"), "{text}");
    assert_eq!(read(proj.path().join("a.txt")), "ours\n");
    let conflicts_dir = proj.path().join(".shadow/conflicts");
    assert!(!conflicts_dir.exists() || fs::read_dir(conflicts_dir).unwrap().next().is_none());
}

#[test]
fn merge_dry_run_keeps_the_files_of_a_conflict_being_resolved() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "a.txt"), "theirs\n").unwrap();
    fs::write(proj.path().join("a.txt"), "ours\n").unwrap();
    let report = conflicts::promote(&engine, "dev", false).unwrap();
    let staged = report.conflicts[0].staged_path.clone();
    fs::write(&staged, "resolved\n").unwrap();

    assert!(!conflicts::promote(&engine, "dev", true).unwrap().clean);
    assert_eq!(read(&staged), "resolved\n");
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("a.txt")), "resolved\n");
}

#[test]
fn merge_dry_run_checks_the_output_name() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    engine.create("a", None).unwrap();
    engine.create("b", None).unwrap();
    assert!(conflicts::integrate(&engine, "a", "b", "a", true).is_err());
    assert!(conflicts::integrate(&engine, "a", "b", "bad name", true).is_err());
    assert!(
        conflicts::integrate(&engine, "a", "b", "c", true)
            .unwrap()
            .clean
    );
}

#[test]
fn exec_timeout_stops_a_stuck_command() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let stuck: &[&str] = if cfg!(windows) {
        &["ping", "-n", "30", "127.0.0.1"]
    } else {
        &["sleep", "30"]
    };
    let mut args = vec!["exec", "dev", "--timeout", "1s", "--"];
    args.extend_from_slice(stuck);
    let started = std::time::Instant::now();
    let out = shadow(proj.path(), &args).output().unwrap();
    assert_eq!(out.status.code(), Some(124));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&out.stderr).contains("was stopped"));
}

#[cfg(unix)]
#[test]
fn exec_timeout_stops_what_the_command_started() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let started = std::time::Instant::now();
    // The child of sh keeps the output pipe open, so this waits for it too.
    let out = shadow(
        proj.path(),
        &[
            "exec",
            "dev",
            "--timeout",
            "1s",
            "--",
            "sh",
            "-c",
            "sleep 30 & sleep 30",
        ],
    )
    .stdin(std::process::Stdio::null())
    .output()
    .unwrap();
    assert_eq!(out.status.code(), Some(124));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn exec_timeout_lets_a_quick_command_finish() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(
        proj.path(),
        &["exec", "dev", "--timeout", "1m", "--", BIN, "--version"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
}

#[test]
fn exec_timeout_rejects_a_bad_duration() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(
        proj.path(),
        &["exec", "dev", "--timeout", "5x", "--", BIN, "--version"],
    )
    .output()
    .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("5x"));
}

#[test]
fn workspace_owner_and_description_show_in_status_json() {
    let proj = project(&[("a.txt", "a\n")]);
    let new = shadow(
        proj.path(),
        &["new", "dev", "--owner", "alice", "-d", "fix the login"],
    )
    .status()
    .unwrap();
    assert!(new.success());
    assert!(
        shadow(proj.path(), &["new", "plain"])
            .status()
            .unwrap()
            .success()
    );

    let out = shadow(proj.path(), &["status", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let find = |name: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .unwrap()
            .clone()
    };
    let dev = find("dev");
    assert_eq!(dev["owner"], "alice");
    assert_eq!(dev["description"], "fix the login");
    let plain = find("plain");
    assert!(plain["owner"].is_null() && plain["description"].is_null());
}

#[test]
fn workspace_owner_and_description_must_be_one_line_of_text() {
    let proj = project(&[("a.txt", "a\n")]);
    let two_lines = shadow(proj.path(), &["new", "dev", "-d", "two\nlines"])
        .output()
        .unwrap();
    assert!(!two_lines.status.success());
    let empty = shadow(proj.path(), &["new", "dev", "--owner", ""])
        .output()
        .unwrap();
    assert!(!empty.status.success());
    for odd in [
        "a\u{202E}b",
        "a\u{2028}b",
        "a\u{200B}b",
        "\u{FEFF}a",
        &"x".repeat(201),
    ] {
        let out = shadow(proj.path(), &["new", "dev", "--owner", odd])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{odd:?}");
    }
}

#[test]
fn workspace_record_without_owner_or_description_still_loads() {
    let old = serde_json::json!({
        "id": uuid::Uuid::new_v4(),
        "name": "old",
        "parent_id": null,
        "path": "/x",
        "created_at": "2026-01-01T00:00:00Z",
        "status": "Active",
    });
    let ws: Workspace = serde_json::from_value(old).unwrap();
    assert!(ws.owner.is_none() && ws.description.is_none());
}

#[test]
fn shadowignore_keeps_listed_paths_out_of_new_workspaces() {
    let proj = project(&[
        (".shadowignore", "data/\n*.log\nsub/keep.txt\n"),
        ("datafile", "d"),
    ]);
    for dir in ["data", "a", "sub"] {
        fs::create_dir_all(proj.path().join(dir)).unwrap();
    }
    for rel in [
        "data/big.bin",
        "x.log",
        "a/b.log",
        "sub/keep.txt",
        "sub/other.txt",
    ] {
        fs::write(proj.path().join(rel), "x").unwrap();
    }
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let ws = Engine::open(proj.path()).unwrap().find("dev").unwrap();
    let ws_dir = Path::new(&ws.path);
    for gone in ["data", "x.log", "a/b.log", "sub/keep.txt"] {
        assert!(!ws_dir.join(gone).exists(), "{gone}");
    }
    for kept in ["sub/other.txt", "datafile"] {
        assert!(ws_dir.join(kept).exists(), "{kept}");
    }
}

#[test]
fn a_merge_refuses_changes_the_project_now_ignores() {
    let proj = project(&[("a.rs", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "a.rs"), "edited\n").unwrap();
    fs::write(proj.path().join(".shadowignore"), "*.rs\n").unwrap();
    let err = format!(
        "{:#}",
        conflicts::promote(&engine, "dev", false).unwrap_err()
    );
    assert!(
        err.contains("a.rs") && err.contains(".shadowignore"),
        "{err}"
    );
    assert_eq!(read(file(&ws, "a.rs")), "edited\n");
    assert!(engine.find("dev").is_ok());
}

#[test]
fn a_merge_refuses_changes_in_a_folder_that_became_build_output_in_the_project() {
    let proj = project(&[("a.txt", "a\n")]);
    put(proj.path(), "target/keep.md", "keep\n");
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let other = engine.create("other", None).unwrap();
    let idle = engine.create("idle", None).unwrap();
    fs::write(file(&ws, "target/notes.md"), "notes\n").unwrap();
    fs::write(file(&ws, "b.txt"), "b\n").unwrap();
    fs::write(file(&other, "a.txt"), "other\n").unwrap();
    fs::write(proj.path().join("Cargo.toml"), "").unwrap();

    for dry_run in [true, false] {
        let err = conflicts::promote(&engine, "dev", dry_run).unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("target/notes.md"), "{err}");
        assert!(!err.contains("keep.md") && !err.contains("b.txt"), "{err}");
    }
    assert!(!proj.path().join("b.txt").exists());
    assert_eq!(read(file(&ws, "target/notes.md")), "notes\n");

    // A workspace that changed nothing in there is not blocked.
    assert!(conflicts::promote(&engine, "other", false).unwrap().clean);
    assert!(conflicts::revert(&engine, "other", None).unwrap().clean);
    assert_eq!(read(proj.path().join("a.txt")), "a\n");
    conflicts::sync(&engine, "idle").unwrap();
    assert!(Path::new(&idle.path).join("Cargo.toml").exists());

    // Doing what the message says makes the merge go through.
    fs::rename(file(&ws, "target/notes.md"), file(&ws, "notes.md")).unwrap();
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(read(proj.path().join("notes.md")), "notes\n");
    assert_eq!(read(proj.path().join("target/keep.md")), "keep\n");
}

#[test]
fn a_sync_or_promote_refuses_to_bring_in_rules_that_hide_the_workspaces_edits() {
    // The project starts to treat the edited file as build output, or to ignore it.
    for (edited, rule, content) in [
        ("target/notes.md", "Cargo.toml", ""),
        ("notes.log", ".shadowignore", "*.log\n"),
    ] {
        let proj = project(&[("a.txt", "a\n")]);
        let p = proj.path();
        json_out(p, &["new", "t", "--task", "--json"], 0);
        let free = new_ws(p, "free");
        let w = PathBuf::from(dev_named(p, "t").path);
        put(&w, edited, "work\n");
        fs::write(p.join(rule), content).unwrap();

        for args in [
            &["sync", "t"][..],
            &["sync", "t", "--clean-only"],
            &["promote", "t", "-m", "done"],
        ] {
            let out = shadow(p, args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?} hid {edited}");
            assert!(err.contains(edited), "{args:?}: {err}");
        }
        // Claim and `sync --all` still work, and report it.
        let claimed = as_agent(p, "bob", &["claim", "--json"]);
        assert!(claimed.status.success());
        let row: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
        assert!(row["needs_sync"].to_string().contains(edited), "{row}");
        let all = json_out(p, &["sync", "--all", "--json"], 0);
        assert_eq!(all["skipped"][0]["workspace"], "t", "{all}");
        assert!(all["skipped"].to_string().contains(edited), "{all}");

        assert!(!w.join(rule).exists());
        let diff = json_out(p, &["diff", "t", "--json"], 0).to_string();
        assert!(diff.contains(edited), "{diff}");
        // A workspace without such edits was updated.
        assert_eq!(all["synced"][0]["workspace"], "free", "{all}");
        assert!(free.join(rule).exists());
    }
}

#[test]
fn files_the_workspace_did_not_change_never_block_it_when_the_project_hides_them() {
    // A build marker stays in the project; an ignore rule comes along with the sync.
    for (kept, rule, content) in [
        ("target/x.txt", "target/CACHEDIR.TAG", ""),
        ("target/x.txt", "Cargo.toml", ""),
        ("env/x.txt", "env/pyvenv.cfg", ""),
        ("x.log", ".shadowignore", "*.log\n"),
    ] {
        let proj = project(&[("a.txt", "a\n")]);
        let p = proj.path();
        put(p, kept, "kept\n");
        json_out(p, &["new", "t", "--task", "--json"], 0);
        let w = PathBuf::from(dev_named(p, "t").path);
        fs::write(w.join("a.txt"), "task\n").unwrap();
        fs::write(p.join(rule), content).unwrap();
        // Something else to sync, so that there is a sync to undo.
        fs::write(p.join("b.txt"), "b\n").unwrap();

        let changed = || {
            let rows = json_out(p, &["diff", "t", "--json"], 0);
            assert!(!rows.to_string().contains(kept), "{kept}: {rows}");
        };
        json_out(p, &["sync", "t", "--json"], 0);
        changed();
        assert!(shadow(p, &["undo"]).status().unwrap().success(), "{kept}");
        assert!(!w.join("b.txt").exists());
        changed();
        json_out(p, &["sync", "t", "--json"], 0);
        json_out(p, &["sync", "t", "--json"], 0);
        changed();
        assert_eq!(read(w.join(kept)), "kept\n");

        let out = as_agent(p, "alice", &["promote", "t", "-m", "done"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{kept}: {err}");
        approve_task(p, "t");
        let merged = json_out(p, &["merge", "t", "--json"], 0);
        assert_eq!(merged["written"], serde_json::json!(["a.txt"]), "{kept}");
        assert_eq!(merged["deleted"], serde_json::json!([]), "{kept}");
        assert_eq!(read(p.join(kept)), "kept\n");
    }
}

#[test]
fn a_task_with_hidden_edits_is_sent_back_and_the_queue_goes_on() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    promoted_task(p, "t", "notes.log", "work\n");
    approve_task(p, "t");
    promoted_task(p, "u", "u.txt", "u\n");
    approve_task(p, "u");
    fs::write(p.join(".shadowignore"), "*.log\n").unwrap();

    let out = json_out(p, &["merge", "--approved", "--json"], 0);
    assert_eq!(out["merged"], serde_json::json!(["u"]), "{out}");
    assert_eq!(out["sent_back"][0]["workspace"], "t", "{out}");
    let reason = out["sent_back"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("notes.log"), "{reason}");
    assert_eq!(task_row(p, "t")["state"], "working");
    assert_eq!(read(file(&dev_named(p, "t"), "notes.log")), "work\n");
}

#[test]
fn shadowignore_keeps_ignored_files_out_of_diff_and_merge() {
    let proj = project(&[(".shadowignore", "*.log\n"), ("x.log", "project log\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let ws = Engine::open(proj.path()).unwrap().find("dev").unwrap();
    fs::write(file(&ws, "y.log"), "ignored\n").unwrap();
    fs::write(file(&ws, "z.txt"), "kept\n").unwrap();

    let diff = shadow(proj.path(), &["diff", "dev", "--json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&diff.stdout);
    assert!(text.contains("z.txt") && !text.contains("y.log"), "{text}");

    assert!(
        shadow(proj.path(), &["merge", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert!(proj.path().join("z.txt").exists());
    assert_eq!(read(proj.path().join("x.log")), "project log\n");
    assert!(!proj.path().join("y.log").exists());
}

#[test]
fn task_states_round_trip_through_status_json() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let state = |proj: &Path| {
        let out = shadow(proj, &["status", "--json"]).output().unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        rows[0].clone()
    };
    assert_eq!(state(proj.path())["state"], "working");
    assert!(state(proj.path())["state_at"].is_string());

    assert!(
        shadow(proj.path(), &["promote", "dev", "-m", "wrote the fix"])
            .status()
            .unwrap()
            .success()
    );
    let row = state(proj.path());
    assert_eq!(
        (row["state"].as_str(), row["summary"].as_str()),
        (Some("review"), Some("wrote the fix"))
    );
    assert!(
        shadow(proj.path(), &["demote", "dev", "-m", "needs work"])
            .status()
            .unwrap()
            .success()
    );

    assert!(
        shadow(proj.path(), &["fail", "dev", "-m", "tests broke"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(state(proj.path())["state"], "failed");

    // Without --task a workspace has no state at all.
    assert!(
        shadow(proj.path(), &["new", "plain"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(proj.path(), &["status", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let plain = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "plain")
        .unwrap();
    assert!(plain["state"].is_null());
}

#[test]
fn done_without_a_name_uses_the_workspace_you_are_in() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let path = shadow(proj.path(), &["path", "dev"]).output().unwrap();
    let path = String::from_utf8_lossy(&path.stdout).trim().to_string();

    let out = Command::new(BIN)
        .current_dir(&path)
        .args(["promote", "-m", "from inside"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = shadow(proj.path(), &["status", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows[0]["state"], "review");
    assert_eq!(rows[0]["summary"], "from inside");
}

#[test]
fn merge_refuses_a_working_task_until_approved_or_forced() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let ws = Engine::open(proj.path()).unwrap().find("dev").unwrap();
    fs::write(file(&ws, "new.txt"), "work\n").unwrap();

    let out = shadow(proj.path(), &["merge", "dev"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("still working"));
    assert!(
        shadow(proj.path(), &["merge", "dev", "--dry-run"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!proj.path().join("new.txt").exists());

    assert!(
        shadow(proj.path(), &["merge", "dev", "--force"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(proj.path().join("new.txt")), "work\n");
}

#[test]
fn wait_returns_when_another_process_promotes_a_task() {
    let proj = project(&[("a.txt", "a\n")]);
    for name in ["a", "b"] {
        assert!(
            shadow(proj.path(), &["new", name, "--task"])
                .status()
                .unwrap()
                .success()
        );
    }
    let mut child = shadow(
        proj.path(),
        &["wait", "a", "b", "--timeout", "30s", "--json"],
    )
    .stdout(std::process::Stdio::piped())
    .spawn()
    .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(
        shadow(proj.path(), &["promote", "b", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );

    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "wait did not return"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert!(status.success());
    let mut text = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut text).unwrap();
    let rows: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rows[0]["name"], "b");
    assert_eq!(rows[0]["state"], "review");
}

#[test]
fn wait_reports_a_workspace_merged_before_it_started() {
    let proj = project(&[("f.txt", "f\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["merge", "dev", "--force"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(proj.path(), &["wait", "dev", "--timeout", "5s", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("merged"));
}

#[test]
fn wait_times_out_with_status_124() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "a", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(proj.path(), &["wait", "a", "--timeout", "1s"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    assert!(String::from_utf8_lossy(&out.stderr).contains("still working: a"));
    assert!(
        !shadow(proj.path(), &["wait", "missing"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn wait_does_not_block_other_commands() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "a", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let mut child = shadow(proj.path(), &["wait", "a", "--timeout", "30s"])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));

    let start = std::time::Instant::now();
    let out = shadow(proj.path(), &["status"]).output().unwrap();
    assert!(out.status.success());
    assert!(start.elapsed() < std::time::Duration::from_secs(10));

    assert!(
        shadow(proj.path(), &["promote", "a", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(child.wait().unwrap().success());
}

/// Run shadow as `agent`, which every command takes as `--agent` first.
fn as_agent(root: &Path, agent: &str, args: &[&str]) -> std::process::Output {
    let mut full = vec!["--agent", agent];
    full.extend_from_slice(args);
    shadow(root, &full).output().unwrap()
}

/// The `status --json --full` row of workspace `name`.
fn task_row(root: &Path, name: &str) -> serde_json::Value {
    let out = shadow(root, &["status", "--json", "--full"])
        .output()
        .unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == name)
        .unwrap()
        .clone()
}

#[test]
fn a_task_goes_from_working_through_review_and_approval_to_merge() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let made = shadow(
        p,
        &[
            "new",
            "dev",
            "--task",
            "--owner",
            "alice",
            "--brief",
            "fix the login",
        ],
    )
    .output()
    .unwrap();
    assert!(made.status.success());
    fs::write(file(&dev_of(p), "login.txt"), "fixed\n").unwrap();

    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "login fixed"])
            .status
            .success()
    );
    assert_eq!(task_row(p, "dev")["state"], "review");
    // An owner cannot approve its own work.
    assert!(
        !as_agent(p, "alice", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "looks good"])
            .status
            .success()
    );
    let row = task_row(p, "dev");
    assert_eq!(row["state"], "approved");
    assert_eq!(row["approvals"][0], "bob");
    assert_eq!(row["brief"], "fix the login");

    assert!(shadow(p, &["merge", "dev"]).status().unwrap().success());
    assert_eq!(read(p.join("login.txt")), "fixed\n");
    let row = task_row(p, "dev");
    assert_eq!(row["status"], "merged");
    assert_eq!(
        row["notes"].as_array().unwrap().last().unwrap()["action"],
        "merge"
    );
}

#[test]
fn two_reviews_need_two_different_agents() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(
            p,
            &["new", "dev", "--task", "--owner", "alice", "--reviews", "2"]
        )
        .status()
        .unwrap()
        .success()
    );
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "done"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    let row = task_row(p, "dev");
    assert_eq!(
        (row["state"].as_str(), row["reviews"].as_u64()),
        (Some("review"), Some(2))
    );
    let text = shadow(p, &["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&text.stdout).contains("approvals 1/2"));

    assert!(
        !as_agent(p, "bob", &["approve", "dev", "-m", "again"])
            .status
            .success()
    );
    // The name can come from SHADOW_AGENT instead of --agent.
    let carol = shadow(p, &["approve", "dev", "-m", "ok"])
        .env("SHADOW_AGENT", "carol")
        .output()
        .unwrap();
    assert!(carol.status.success());
    assert_eq!(task_row(p, "dev")["state"], "approved");
}

#[test]
fn demote_sends_a_task_back_to_working_with_the_findings() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(
            p,
            &["new", "dev", "--task", "--owner", "alice", "--reviews", "2"]
        )
        .status()
        .unwrap()
        .success()
    );
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "done"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );

    // The owner cannot demote its own work.
    assert!(
        !as_agent(p, "alice", &["demote", "dev", "-m", "no"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "carol", &["demote", "dev", "-m", "tests fail"])
            .status
            .success()
    );
    let row = task_row(p, "dev");
    assert_eq!(row["state"], "working");
    assert_eq!(row["approvals"], serde_json::json!([]));
    let last = row["notes"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (
            last["action"].as_str(),
            last["by"].as_str(),
            last["text"].as_str()
        ),
        (Some("demote"), Some("carol"), Some("tests fail"))
    );
    assert!(!shadow(p, &["merge", "dev"]).status().unwrap().success());
}

#[test]
fn only_the_owner_promotes_its_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "alice"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["new", "plain", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        !as_agent(p, "bob", &["promote", "dev", "-m", "x"])
            .status
            .success()
    );
    assert!(
        !shadow(p, &["promote", "dev", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "x"])
            .status
            .success()
    );
    // A task without an owner can be promoted by anyone.
    assert!(
        shadow(p, &["promote", "plain", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn a_task_in_review_is_frozen_until_it_is_approved_or_demoted() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let ws = dev_of(p);
    let ws_dir = Path::new(&ws.path);
    assert!(
        shadow(ws_dir, &["commit", "-m", "before review"])
            .status()
            .unwrap()
            .success()
    );
    let log = shadow(p, &["log", "--json"]).output().unwrap();
    let commits: serde_json::Value = serde_json::from_slice(&log.stdout).unwrap();
    let checkpoint = commits[0]["id"].as_str().unwrap().to_string();

    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    let refused = |out: std::process::Output| {
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("in review"));
    };
    refused(
        shadow(p, &["exec", "dev", "--", BIN, "status"])
            .output()
            .unwrap(),
    );
    refused(shadow(p, &["sync", "dev"]).output().unwrap());
    refused(shadow(p, &["checkout", "dev"]).output().unwrap());
    refused(
        shadow(p, &["restore", checkpoint.as_str()])
            .output()
            .unwrap(),
    );
    refused(shadow(ws_dir, &["commit", "-m", "late"]).output().unwrap());
    assert!(!shadow(p, &["merge", "dev"]).status().unwrap().success());

    assert!(
        shadow(p, &["demote", "dev", "-m", "more work"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(ws_dir, &["commit", "-m", "after demote"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn a_done_record_from_before_promotion_loads_as_review() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let engine = Engine::open(p).unwrap();
    let mut old = serde_json::to_value(engine.find("dev").unwrap()).unwrap();
    old["state"] = serde_json::json!("done");
    engine
        .db()
        .put_workspace(&serde_json::from_value::<Workspace>(old).unwrap())
        .unwrap();
    drop(engine);
    assert_eq!(task_row(p, "dev")["state"], "review");
}

#[test]
fn a_brief_can_come_from_a_file_and_reviews_must_be_positive() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let dir = tempfile::tempdir().unwrap();
    let brief = dir.path().join("brief.md");
    fs::write(&brief, "line one\nline two\n").unwrap();
    let brief = brief.to_str().unwrap();
    assert!(
        shadow(p, &["new", "dev", "--task", "--brief-file", brief])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(task_row(p, "dev")["brief"], "line one\nline two\n");
    assert!(
        !shadow(p, &["new", "x", "--task", "--reviews", "0"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        !shadow(p, &["new", "y", "--brief", "no task"])
            .status()
            .unwrap()
            .success()
    );
}

/// The names of all workspaces `status --json` lists.
fn workspace_names(root: &Path) -> Vec<String> {
    let out = shadow(root, &["status", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn two_concurrent_claims_never_get_the_same_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for name in ["a", "b"] {
        assert!(
            shadow(p, &["new", name, "--task"])
                .status()
                .unwrap()
                .success()
        );
    }
    let claim = |agent: &str| {
        shadow(p, &["--agent", agent, "claim", "--json"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (first, second) = (claim("x1"), claim("x2"));
    let names: Vec<String> = [first, second]
        .into_iter()
        .map(|child| {
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            row["name"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1]);
}

#[test]
fn claim_on_an_empty_queue_exits_3() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["init"]).status().unwrap().success());
    let out = shadow(p, &["--agent", "alice", "claim"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing to claim"));

    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "bob"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["--agent", "alice", "claim"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn a_reviewer_claim_makes_a_copy_that_approve_drops() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "alice"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_of(p), "fix.txt"), "fixed\n").unwrap();
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "ready"])
            .status
            .success()
    );

    let claimed = as_agent(p, "bob", &["claim", "--role", "reviewer", "--json"]);
    assert!(
        claimed.status.success(),
        "{}",
        String::from_utf8_lossy(&claimed.stderr)
    );
    let row: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(row["name"], "dev");
    let copy = Path::new(row["path"].as_str().unwrap());
    assert_eq!(read(copy.join("fix.txt")), "fixed\n");
    assert!(workspace_names(p).contains(&"dev.review-bob".to_string()));

    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "tested"])
            .status
            .success()
    );
    assert!(!workspace_names(p).contains(&"dev.review-bob".to_string()));
    assert_eq!(task_row(p, "dev")["state"], "approved");
}

#[test]
fn a_reviewer_release_drops_its_copy_and_frees_the_review() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "alice"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "ready"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "bob", &["claim", "--role", "reviewer"])
            .status
            .success()
    );
    // While reserved, nobody else can claim the review.
    assert_eq!(
        as_agent(p, "carol", &["claim", "--role", "reviewer"])
            .status
            .code(),
        Some(3)
    );

    assert!(
        as_agent(p, "bob", &["release", "dev", "-m", "no time"])
            .status
            .success()
    );
    assert!(!workspace_names(p).contains(&"dev.review-bob".to_string()));
    assert!(
        as_agent(p, "carol", &["claim", "--role", "reviewer"])
            .status
            .success()
    );
}

#[test]
fn release_puts_the_task_back_in_the_queue() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--brief", "fix the login"])
            .status()
            .unwrap()
            .success()
    );
    let out = as_agent(p, "alice", &["claim", "--json"]);
    assert!(out.status.success());
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (row["name"].as_str(), row["brief"].as_str()),
        (Some("dev"), Some("fix the login"))
    );
    assert_eq!(as_agent(p, "bob", &["claim"]).status.code(), Some(3));

    // Only the owner can release it.
    assert!(
        !as_agent(p, "bob", &["release", "dev", "-m", "mine now"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "alice", &["release", "dev", "-m", "back to the queue"])
            .status
            .success()
    );
    assert!(as_agent(p, "bob", &["claim"]).status.success());
    assert_eq!(task_row(p, "dev")["owner"], "bob");
}

#[test]
fn reassign_changes_the_owner_and_task_shows_brief_and_notes() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(
            p,
            &[
                "new",
                "dev",
                "--task",
                "--owner",
                "alice",
                "--brief",
                "fix the login"
            ]
        )
        .status()
        .unwrap()
        .success()
    );
    assert!(
        shadow(p, &["reassign", "dev", "bob"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["task", "dev", "--json"]).output().unwrap();
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (row["owner"].as_str(), row["brief"].as_str()),
        (Some("bob"), Some("fix the login"))
    );
    let last = row["notes"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (last["action"].as_str(), last["text"].as_str()),
        (Some("reassign"), Some("owner is now bob"))
    );

    let out = shadow(p, &["task", "--agent", "bob"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("dev: owner, working"));
    let out = shadow(p, &["task", "--agent", "alice", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
        serde_json::json!([])
    );
}

#[test]
fn conflicts_are_listed_and_resolved_by_taking_a_side() {
    let (proj, engine, _) = conflicted();
    drop(engine);
    let list = |proj: &Path| {
        let out = shadow(proj, &["conflicts", "dev", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let rows = list(proj.path());
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|r| r["resolved"] == false)
    );

    assert!(
        shadow(proj.path(), &["resolve", "dev", "f.txt", "--take", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["resolve", "dev", "g.txt", "--take", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        list(proj.path())
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["resolved"] == true)
    );
    assert!(
        shadow(proj.path(), &["merge", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(proj.path().join("f.txt")), "ours\n");
    assert_eq!(read(proj.path().join("g.txt")), "ours\n");
}

#[test]
fn conflicts_can_take_the_project_side() {
    let (proj, engine, _) = conflicted();
    drop(engine);
    assert!(
        shadow(
            proj.path(),
            &["resolve", "dev", "f.txt", "--take", "project"]
        )
        .status()
        .unwrap()
        .success()
    );
    assert!(
        shadow(
            proj.path(),
            &["resolve", "dev", "g.txt", "--take", "project"]
        )
        .status()
        .unwrap()
        .success()
    );
    assert!(
        shadow(proj.path(), &["merge", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(proj.path().join("f.txt")), "theirs\n");
}

#[test]
fn resolve_takes_only_a_source_when_combining_workspaces() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let a = engine.create("a", None).unwrap();
    let b = engine.create("b", None).unwrap();
    fs::write(file(&a, "f.txt"), "from a\n").unwrap();
    fs::write(file(&b, "f.txt"), "from b\n").unwrap();
    assert!(
        !conflicts::integrate(&engine, "a", "b", "c", false)
            .unwrap()
            .clean
    );
    assert!(conflicts::take_side(&engine, "a+b", "f.txt", "project").is_err());
    conflicts::take_side(&engine, "a+b", "f.txt", "a").unwrap();
    assert!(
        conflicts::integrate(&engine, "a", "b", "c", false)
            .unwrap()
            .clean
    );
    let c = engine.find("c").unwrap();
    assert_eq!(read(file(&c, "f.txt")), "from a\n");
}

#[test]
fn resolve_accepts_the_key_of_a_two_workspace_merge() {
    let dir = project(&[("a.txt", "one\n")]);
    let root = dir.path();
    assert!(shadow(root, &["init"]).status().unwrap().success());
    for (ws, body) in [("a", "from a\n"), ("b", "from b\n")] {
        assert!(shadow(root, &["new", ws]).status().unwrap().success());
        fs::write(file(&dev_named(root, ws), "a.txt"), body).unwrap();
    }
    assert!(
        !shadow(root, &["merge", "a", "b", "--out", "c"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(root, &["resolve", "a+b", "a.txt", "--take", "b"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn resolve_refuses_unknown_and_escaping_paths() {
    let (proj, engine, _) = conflicted();
    drop(engine);
    for path in ["missing.txt", "../x"] {
        let out = shadow(proj.path(), &["resolve", "dev", path, "--take", "dev"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{path}");
    }
    assert_eq!(read(proj.path().join("f.txt")), "theirs\n");
}

#[test]
fn resolve_refuses_a_side_where_the_file_was_deleted() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "ours\n").unwrap();
    fs::remove_file(proj.path().join("f.txt")).unwrap();
    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert!(!report.clean);
    drop(engine);

    let out = shadow(
        proj.path(),
        &["resolve", "dev", "f.txt", "--take", "project"],
    )
    .output()
    .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("deleted there"));
}

#[test]
fn abort_forgets_the_merge_and_the_next_merge_conflicts_again() {
    let (proj, engine, _) = conflicted();
    let staging = engine.staging_dir("dev");
    drop(engine);
    assert!(staging.exists());
    assert!(
        shadow(proj.path(), &["merge", "dev", "--abort"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!staging.exists());
    assert!(!proj.path().join(".shadow/conflicts/dev.json").exists());

    let out = shadow(proj.path(), &["merge", "dev"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(proj.path().join(".shadow/conflicts/dev.json").exists());
    assert_eq!(read(proj.path().join("f.txt")), "theirs\n");
}

/// The workspace `dev`, read with the database closed again afterwards.
fn dev_of(proj: &Path) -> Workspace {
    dev_named(proj, "dev")
}

fn dev_named(proj: &Path, name: &str) -> Workspace {
    Engine::open(proj).unwrap().find(name).unwrap()
}

#[test]
fn sync_brings_project_changes_into_the_workspace() {
    let proj = project(&[("f.txt", "base\n"), ("gone.txt", "base\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(proj.path().join("f.txt"), "project\n").unwrap();
    fs::write(proj.path().join("new.txt"), "fresh\n").unwrap();
    fs::remove_file(proj.path().join("gone.txt")).unwrap();

    let out = shadow(proj.path(), &["sync", "dev"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("synced 3 file(s)"));
    let ws = dev_of(proj.path());
    assert_eq!(read(file(&ws, "f.txt")), "project\n");
    assert_eq!(read(file(&ws, "new.txt")), "fresh\n");
    assert!(!file(&ws, "gone.txt").exists());
}

#[test]
fn sync_merges_different_lines_and_marks_the_same_line() {
    let proj = project(&[
        ("f.txt", "one\ntwo\nthree\n"),
        ("g.txt", "a\nb\nc\n"),
        ("h.txt", "x\n"),
    ]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let ws = dev_of(proj.path());
    fs::write(file(&ws, "f.txt"), "ONE\ntwo\nthree\n").unwrap();
    fs::write(file(&ws, "g.txt"), "a\nb\nC\n").unwrap();
    fs::write(file(&ws, "h.txt"), "x-ws\n").unwrap();
    fs::write(proj.path().join("f.txt"), "one\ntwo\nTHREE\n").unwrap();
    fs::write(proj.path().join("g.txt"), "A\nb\nc\n").unwrap();
    fs::write(proj.path().join("h.txt"), "x-proj\n").unwrap();

    let out = shadow(proj.path(), &["sync", "dev"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 conflict(s)"));
    assert_eq!(read(file(&ws, "f.txt")), "ONE\ntwo\nTHREE\n");
    assert_eq!(read(file(&ws, "g.txt")), "A\nb\nC\n");
    assert!(read(file(&ws, "h.txt")).contains("<<<<<<< workspace"));

    // Refused until the markers are gone.
    let out = shadow(proj.path(), &["merge", "dev"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("sync conflicts"));
    assert_eq!(read(proj.path().join("f.txt")), "one\ntwo\nTHREE\n");

    fs::write(file(&ws, "h.txt"), "resolved\n").unwrap();
    assert!(
        shadow(proj.path(), &["merge", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(proj.path().join("h.txt")), "resolved\n");
    // The workspace's own change is applied once, and the project's own change is kept.
    assert_eq!(read(proj.path().join("f.txt")), "ONE\ntwo\nTHREE\n");
    assert_eq!(read(proj.path().join("g.txt")), "A\nb\nC\n");
    assert!(!file(&ws, ".shadow-sync-conflicts.json").exists());
}

#[test]
fn undo_of_a_sync_restores_the_workspace_and_its_baseline() {
    let proj = project(&[("f.txt", "base\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let ws = dev_of(proj.path());
    fs::write(file(&ws, "mine.txt"), "mine\n").unwrap();
    fs::write(proj.path().join("f.txt"), "project\n").unwrap();
    assert!(
        shadow(proj.path(), &["sync", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(file(&ws, "f.txt")), "project\n");

    assert!(shadow(proj.path(), &["undo"]).status().unwrap().success());
    assert_eq!(read(file(&ws, "f.txt")), "base\n");
    assert_eq!(read(file(&ws, "mine.txt")), "mine\n");
    // The baseline is back too, so the same project change is still pending.
    let out = shadow(proj.path(), &["sync", "dev", "--json"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("f.txt"));
}

#[test]
fn sync_refuses_a_workspace_started_from_another() {
    let proj = project(&[("f.txt", "f\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let a = engine.create("a", None).unwrap();
    fs::write(file(&a, "parent.txt"), "parent\n").unwrap();
    let b = engine.create("b", Some("a")).unwrap();
    assert!(conflicts::sync(&engine, "b").is_err());
    assert_eq!(read(file(&b, "parent.txt")), "parent\n");
}

#[test]
fn sync_keeps_a_folder_where_the_project_has_a_file() {
    let proj = project(&[("f.txt", "f\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::remove_file(file(&ws, "f.txt")).unwrap();
    fs::create_dir(file(&ws, "f.txt")).unwrap();
    fs::write(file(&ws, "f.txt").join("inner"), "mine\n").unwrap();
    fs::write(proj.path().join("f.txt"), "changed\n").unwrap();
    for _ in 0..2 {
        let report = conflicts::sync(&engine, "dev").unwrap();
        assert_eq!(report.conflicts, ["f.txt"]);
    }
    assert_eq!(read(file(&ws, "f.txt").join("inner")), "mine\n");
}

#[test]
fn undo_of_a_sync_keeps_edits_made_after_it() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(proj.path().join("f.txt"), "project\n").unwrap();
    conflicts::sync(&engine, "dev").unwrap();
    fs::write(file(&ws, "f.txt"), "edited after\n").unwrap();
    let err = format!("{:#}", engine.undo().unwrap_err());
    assert!(err.contains("f.txt"), "{err}");
    assert_eq!(read(file(&ws, "f.txt")), "edited after\n");
}

#[test]
fn restore_of_a_checkpoint_from_before_a_sync_is_refused() {
    let proj = project(&[("f.txt", "base\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    let ws = dev_of(proj.path());
    let engine = Engine::open(proj.path()).unwrap();
    let before = engine.commit(Path::new(&ws.path), "before").unwrap();
    drop(engine);
    fs::write(proj.path().join("f.txt"), "project\n").unwrap();
    assert!(
        shadow(proj.path(), &["sync", "dev"])
            .status()
            .unwrap()
            .success()
    );

    let engine = Engine::open(proj.path()).unwrap();
    let err = engine
        .restore(&format!("{:.8}", before.id.to_string()))
        .unwrap_err();
    assert!(
        err.to_string().contains("taken before the last sync"),
        "{err:#}"
    );
}

#[test]
fn a_merge_leaves_others_behind_until_a_claim_catches_them_up() {
    let proj = project(&[("f.txt", "one\ntwo\nthree\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "a"]).status().unwrap().success());
    assert!(
        shadow(p, &["new", "b", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "a"), "f.txt"), "ONE\ntwo\nthree\n").unwrap();
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());

    let status: serde_json::Value =
        serde_json::from_slice(&shadow(p, &["status", "--json"]).output().unwrap().stdout).unwrap();
    let b = status
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "b")
        .unwrap();
    assert_eq!(b["behind"], true);
    assert_eq!(read(file(&dev_named(p, "b"), "f.txt")), "one\ntwo\nthree\n");

    let claimed = as_agent(p, "bob", &["claim", "--json"]);
    let row: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(row["synced"], serde_json::json!(["f.txt"]));
    assert_eq!(read(file(&dev_named(p, "b"), "f.txt")), "ONE\ntwo\nthree\n");
}

#[test]
fn promote_is_refused_when_the_task_conflicts_with_the_project() {
    let proj = project(&[("f.txt", "one\ntwo\nthree\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "c", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "c"), "f.txt"), "one\nTWO\nthree\n").unwrap();
    fs::write(p.join("f.txt"), "one\nproj\nthree\n").unwrap();

    let out = shadow(p, &["promote", "c", "-m", "ready"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("conflicts in f.txt"));
    assert_eq!(read(file(&dev_named(p, "c"), "f.txt")), "one\nTWO\nthree\n");
}

#[test]
fn sync_all_updates_clean_workspaces_and_lists_the_conflicting_one() {
    let proj = project(&[("f.txt", "base\n"), ("g.txt", "base\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "clean"]).status().unwrap().success());
    assert!(shadow(p, &["new", "dirty"]).status().unwrap().success());
    fs::write(file(&dev_named(p, "dirty"), "f.txt"), "dirty\n").unwrap();
    fs::write(p.join("f.txt"), "proj\n").unwrap();
    fs::write(p.join("g.txt"), "gproj\n").unwrap();

    let out = shadow(p, &["sync", "--all"]).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("updated: clean (2 files)"), "{text}");
    assert!(
        text.contains("needs sync (conflicts, left as it was): dirty: f.txt"),
        "{text}"
    );
    let dirty = dev_named(p, "dirty");
    assert_eq!(read(file(&dirty, "f.txt")), "dirty\n");
    assert!(!file(&dirty, conflicts::SYNC_CONFLICTS).exists());
    assert_eq!(read(file(&dev_named(p, "clean"), "g.txt")), "gproj\n");

    let refused = shadow(p, &["sync", "dirty", "--clean-only"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(read(file(&dirty, "f.txt")), "dirty\n");
}

#[test]
fn revert_takes_back_one_merge_and_keeps_the_others() {
    let proj = project(&[("f.txt", "one\ntwo\nthree\n"), ("g.txt", "x\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "a"]).status().unwrap().success());
    assert!(shadow(p, &["new", "b"]).status().unwrap().success());
    fs::write(file(&dev_named(p, "a"), "f.txt"), "ONE\ntwo\nthree\n").unwrap();
    fs::write(file(&dev_named(p, "b"), "g.txt"), "y\n").unwrap();
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());
    assert!(shadow(p, &["merge", "b"]).status().unwrap().success());

    assert!(shadow(p, &["revert", "a"]).status().unwrap().success());
    assert_eq!(read(p.join("f.txt")), "one\ntwo\nthree\n");
    assert_eq!(read(p.join("g.txt")), "y\n");
}

#[test]
fn undo_right_after_a_revert_brings_the_merge_back() {
    let proj = project(&[("f.txt", "one\ntwo\nthree\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "a"]).status().unwrap().success());
    fs::write(file(&dev_named(p, "a"), "f.txt"), "ONE\ntwo\nthree\n").unwrap();
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());
    assert!(shadow(p, &["revert", "a"]).status().unwrap().success());
    assert_eq!(read(p.join("f.txt")), "one\ntwo\nthree\n");

    assert!(shadow(p, &["undo"]).status().unwrap().success());
    assert_eq!(read(p.join("f.txt")), "ONE\ntwo\nthree\n");
}

#[test]
fn fail_needs_a_working_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["fail", "dev", "-m", "too late"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a working task"));
}

#[test]
fn undo_cannot_change_a_task_in_review() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(p.join("a.txt"), "b\n").unwrap();
    assert!(shadow(p, &["sync", "dev"]).status().unwrap().success());
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );

    let out = shadow(p, &["undo"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("in review"));
    assert_eq!(read(file(&dev_of(p), "a.txt")), "b\n");
}

#[test]
fn promote_is_refused_while_an_exec_runs() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    // The inner promote runs while the exec still holds the workspace.
    let _ = shadow(p, &["exec", "dev", "--", BIN, "promote", "dev", "-m", "hi"]).status();
    assert_eq!(task_row(p, "dev")["state"], "working");
}

#[test]
fn wait_for_review_is_met_by_an_approval() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "rev", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    let out = shadow(p, &["wait", "dev", "--state", "review", "--timeout", "5s"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("approved"));
}

#[test]
fn reassign_needs_a_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "plain"]).status().unwrap().success());
    let out = shadow(p, &["reassign", "plain", "bob"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a task"));
}

#[test]
fn a_review_copy_is_not_a_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "rev", &["claim", "--role", "reviewer"])
            .status
            .success()
    );

    let copy = "dev.review-rev";
    let out = shadow(p, &["promote", copy, "-m", "x"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is a review copy, not a task"));
    assert!(!shadow(p, &["merge", copy]).status().unwrap().success());
    let out = shadow(p, &["reassign", copy, "bob"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("review copy"));
}

#[test]
fn approving_drops_the_review_copy_outside_the_undo_log() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "rev", &["claim", "--role", "reviewer"])
            .status
            .success()
    );
    assert!(workspace_names(p).contains(&"dev.review-rev".to_string()));

    assert!(
        as_agent(p, "rev", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    assert!(!workspace_names(p).contains(&"dev.review-rev".to_string()));
    let _ = shadow(p, &["undo"]).status();
    assert!(!workspace_names(p).contains(&"dev.review-rev".to_string()));
}

#[test]
fn merging_a_reviewed_task_drops_its_review_copy() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "rev", &["claim", "--role", "reviewer"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "rev", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    assert!(shadow(p, &["merge", "dev"]).status().unwrap().success());
    assert!(!workspace_names(p).contains(&"dev.review-rev".to_string()));
}

#[test]
fn only_the_owner_releases_a_task_while_it_is_working() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "w", &["claim", "--role", "worker"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "w", &["promote", "dev", "-m", "ready"])
            .status
            .success()
    );
    let out = as_agent(p, "w", &["release", "dev", "-m", "stop"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("under review"));
}

#[test]
fn a_bad_agent_name_fails_before_a_task_is_claimed() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(p, &["promote", "dev", "-m", "ready"])
            .status()
            .unwrap()
            .success()
    );
    let out = as_agent(p, "bad name", &["claim", "--role", "reviewer"]);
    assert!(!out.status.success());
    let out = shadow(p, &["task", "dev", "--json"]).output().unwrap();
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(row["reviewer"].is_null());
}

/// Runs `args` in `dir`; stdout must be exactly one JSON value, with the exit code `code`.
fn json_out(dir: &Path, args: &[&str], code: i32) -> serde_json::Value {
    let out = shadow(dir, args).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{args:?} printed {:?}: {e}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[test]
fn every_command_prints_one_json_value() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let init = json_out(p, &["init", "--agents", "--json"], 0);
    assert!(init["root"].is_string() && init["reflinks"].is_boolean());

    let dev = json_out(p, &["new", "dev", "--json"], 0);
    let ws_path = dev["path"].as_str().unwrap().to_string();
    let ws = Path::new(&ws_path);
    fs::write(ws.join("a.txt"), "dev\n").unwrap();
    let job = json_out(p, &["new", "job", "--task", "--brief", "fix", "--json"], 0);
    assert_eq!(job["name"], "job");
    json_out(p, &["new", "stuck", "--task", "--json"], 0);
    json_out(p, &["new", "idle", "--task", "--json"], 0);

    assert!(json_out(p, &["status", "--json"], 0).is_array());
    assert_eq!(
        json_out(p, &["diff", "dev", "--json"], 0)[0]["change"],
        "modified"
    );
    let ran = json_out(p, &["exec", "dev", "--json", "--", BIN, "--version"], 0);
    assert_eq!(
        (ran["exit_code"].as_i64(), ran["timed_out"].as_bool()),
        (Some(0), Some(false))
    );
    assert_eq!(ran["truncated"], false);

    let commit = json_out(ws, &["commit", "-m", "first", "--json"], 0);
    assert_eq!(json_out(p, &["log", "--json"], 0)[0]["message"], "first");
    let id = commit["id"].as_str().unwrap();
    assert_eq!(
        json_out(ws, &["restore", id, "--json"], 0)["message"],
        "first"
    );
    assert_eq!(json_out(p, &["path", "dev", "--json"], 0)["name"], "dev");
    assert_eq!(json_out(p, &["task", "job", "--json"], 0)["name"], "job");

    // The worker's loop: claim, release, claim again, promote.
    assert_eq!(
        json_out(p, &["claim", "--agent", "w1", "--json"], 0)["role"],
        "worker"
    );
    let released = json_out(
        p,
        &["release", "job", "--agent", "w1", "-m", "back", "--json"],
        0,
    );
    assert_eq!(released["state"], "working");
    json_out(p, &["claim", "--agent", "w1", "--json"], 0);
    let promoted = json_out(
        p,
        &["promote", "job", "-m", "done", "--agent", "w1", "--json"],
        0,
    );
    assert_eq!(promoted["state"], "review");

    // The reviewer's loop: claim, demote, promote again, approve.
    let claimed = json_out(
        p,
        &["claim", "--role", "reviewer", "--agent", "r1", "--json"],
        0,
    );
    assert_eq!(claimed["role"], "reviewer");
    let demoted = json_out(
        p,
        &["demote", "job", "-m", "fix", "--agent", "r1", "--json"],
        0,
    );
    assert_eq!(demoted["state"], "working");
    json_out(
        p,
        &["promote", "job", "-m", "again", "--agent", "w1", "--json"],
        0,
    );
    let approved = json_out(
        p,
        &["approve", "job", "-m", "ok", "--agent", "r1", "--json"],
        0,
    );
    assert_eq!(approved["state"], "approved");
    assert_eq!(
        json_out(p, &["wait", "job", "--json"], 0)[0]["state"],
        "approved"
    );

    let owned = json_out(p, &["reassign", "stuck", "w3", "--json"], 0);
    assert_eq!(owned["owner"], "w3");
    let failed = json_out(
        p,
        &["fail", "stuck", "--agent", "w3", "-m", "no", "--json"],
        0,
    );
    assert_eq!(failed["state"], "failed");

    let dry = json_out(p, &["merge", "job", "--dry-run", "--json"], 0);
    assert_eq!(dry["merged"], true);
    assert_eq!(json_out(p, &["merge", "job", "--json"], 0)["merged"], true);
    assert!(json_out(p, &["sync", "dev", "--json"], 0).is_object());

    // A conflict exits 1 with the report alone, then abort, conflicts, resolve and merge.
    fs::write(p.join("a.txt"), "root\n").unwrap();
    assert_eq!(json_out(p, &["merge", "dev", "--json"], 1)["merged"], false);
    assert_eq!(
        json_out(p, &["merge", "dev", "--abort", "--json"], 0)["aborted"],
        true
    );
    json_out(p, &["merge", "dev", "--json"], 1);
    assert!(
        !json_out(p, &["conflicts", "--json"], 0)
            .as_array()
            .unwrap()
            .is_empty()
    );
    let taken = json_out(
        p,
        &["resolve", "dev", "a.txt", "--take", "project", "--json"],
        0,
    );
    assert_eq!(taken["take"], "project");
    assert_eq!(json_out(p, &["merge", "dev", "--json"], 0)["merged"], true);

    json_out(p, &["new", "tmp", "--json"], 0);
    assert_eq!(json_out(p, &["drop", "tmp", "--json"], 0)["name"], "tmp");
    assert!(json_out(p, &["undo", "--json"], 0)["operation"].is_string());
}

#[test]
fn json_failures_print_one_error_object() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    json_out(p, &["init", "--json"], 0);
    let err = json_out(p, &["task", "nope", "--json"], 1);
    assert_eq!(err["code"], 1);
    assert!(!err["error"].as_str().unwrap().is_empty());

    let none = json_out(p, &["claim", "--agent", "w9", "--json"], 3);
    assert_eq!(
        none,
        serde_json::json!({"error": "nothing to claim", "code": 3})
    );

    json_out(p, &["new", "idle", "--task", "--json"], 0);
    let timed = json_out(p, &["wait", "idle", "--timeout", "1", "--json"], 124);
    assert_eq!(timed["code"], 124);
    assert!(timed["error"].as_str().unwrap().contains("idle"));
}

#[test]
fn exec_json_reports_exit_code_output_and_truncation() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let dev = json_out(p, &["new", "dev", "--json"], 0);
    let ws = Path::new(dev["path"].as_str().unwrap());

    let bad = json_out(
        p,
        &["exec", "dev", "--json", "--", BIN, "no-such-command"],
        1,
    );
    assert_eq!(
        (bad["exit_code"].as_i64(), bad["timed_out"].as_bool()),
        (Some(1), Some(false))
    );
    assert!(!bad["stderr"].as_str().unwrap().is_empty());
    assert!(ws.exists());

    #[cfg(unix)]
    let long = ["head", "-c", "25000", "/dev/zero"];
    #[cfg(windows)]
    let long = ["powershell", "-NoProfile", "-Command", "'x' * 25000"];
    let mut args = vec!["exec", "dev", "--json", "--"];
    args.extend(long);
    let out = json_out(p, &args, 0);
    assert_eq!(out["truncated"], true);
    assert_eq!(out["stdout"].as_str().unwrap().chars().count(), 20_000);
}

/// On NTFS a workspace folder named like a short name can be another name for
/// `.shadow` or `.shadow-workspaces` in the project: merging it must not write there.
#[cfg(windows)]
#[test]
fn merge_refuses_short_names_that_could_reach_shadow_state() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for (i, rel) in [
        "SH0F3A~1/x.txt",
        "SHADOW~9/merge-queue.json",
        "GIT~9/config",
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("w{i}");
        let ws = new_ws(p, &name);
        let target = ws.join(rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "planted\n").unwrap();
        // Treated like `.shadow` itself: never part of the workspace, never merged.
        let _ = shadow(p, &["merge", &name]).output().unwrap();
        assert!(!p.join(rel).exists(), "{rel} reached the project");
    }
    assert!(!p.join(".shadow/merge-queue.json").exists());
}

#[test]
fn exec_json_returns_while_a_background_process_runs() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "dev");
    let cmd: &[&str] = if cfg!(windows) {
        &["cmd", "/C", "start /B ping -n 9 127.0.0.1 >nul & echo hi"]
    } else {
        &["sh", "-c", "sleep 8 & echo hi"]
    };
    let started = std::time::Instant::now();
    // .output() reads through pipes, as the MCP server will.
    let out = shadow(p, &[&["exec", "dev", "--json", "--"], cmd].concat())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn exec_json_reports_a_timeout() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    json_out(p, &["new", "dev", "--json"], 0);
    json_out(p, &["new", "idle", "--task", "--json"], 0);
    let out = json_out(
        p,
        &[
            "exec",
            "dev",
            "--json",
            "--timeout",
            "1",
            "--",
            BIN,
            "wait",
            "idle",
        ],
        124,
    );
    assert_eq!(
        (out["exit_code"].as_i64(), out["timed_out"].as_bool()),
        (Some(124), Some(true))
    );
}

/// Path of a new plain workspace `name`.
fn new_ws(p: &Path, name: &str) -> PathBuf {
    PathBuf::from(
        json_out(p, &["new", name, "--json"], 0)["path"]
            .as_str()
            .unwrap(),
    )
}

/// A task `name` that changes `rel` to `data` and is promoted by alice.
fn promoted_task(p: &Path, name: &str, rel: &str, data: &str) {
    let made = json_out(p, &["new", name, "--task", "--json"], 0);
    fs::write(Path::new(made["path"].as_str().unwrap()).join(rel), data).unwrap();
    assert!(
        as_agent(p, "alice", &["promote", name, "-m", "done"])
            .status
            .success()
    );
}

/// Approve task `name` as bob, who does not own it.
fn approve_task(p: &Path, name: &str) {
    assert!(
        as_agent(p, "bob", &["approve", name, "-m", "ok"])
            .status
            .success()
    );
}

#[test]
fn merging_several_workspaces_goes_in_the_order_given() {
    let proj = project(&[("f.txt", "1\n2\n3\n4\n5\n")]);
    let p = proj.path();
    let x = new_ws(p, "x");
    let y = new_ws(p, "y");
    let z = new_ws(p, "z");
    fs::write(x.join("f.txt"), "X\n2\n3\n4\n5\n").unwrap();
    fs::write(y.join("f.txt"), "1\n2\n3\n4\nY\n").unwrap();
    fs::write(z.join("z.txt"), "z\n").unwrap();

    let out = json_out(p, &["merge", "x", "y", "z", "--json"], 0);
    assert_eq!(out["merged"], serde_json::json!(["x", "y", "z"]));
    assert_eq!(read(p.join("f.txt")), "X\n2\n3\n4\nY\n");
    assert_eq!(read(p.join("z.txt")), "z\n");
}

#[test]
fn approved_tasks_merge_in_approval_order_and_skip_the_rest() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let p = proj.path();
    promoted_task(p, "a", "a.txt", "A\n");
    promoted_task(p, "b", "b.txt", "B\n");
    promoted_task(p, "c", "c.txt", "C\n");
    approve_task(p, "b");
    approve_task(p, "a");

    let out = json_out(p, &["merge", "--approved", "--json"], 0);
    assert_eq!(out["merged"], serde_json::json!(["b", "a"]));
    assert_eq!(read(p.join("a.txt")), "A\n");
    assert_eq!(read(p.join("b.txt")), "B\n");
    assert_eq!(read(p.join("c.txt")), "c\n");
    assert_eq!(task_row(p, "c")["state"], "review");

    let none = json_out(p, &["merge", "--approved", "--json"], 0);
    assert_eq!(none["merged"], serde_json::json!([]));
}

#[test]
fn a_conflicting_task_is_sent_back_and_the_queue_goes_on() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    promoted_task(p, "t", "f.txt", "TASK\n");
    approve_task(p, "t");
    fs::write(new_ws(p, "a").join("f.txt"), "A\n").unwrap();
    fs::write(new_ws(p, "c").join("c.txt"), "c\n").unwrap();

    let out = json_out(p, &["merge", "a", "t", "c", "--json"], 0);
    assert_eq!(out["merged"], serde_json::json!(["a", "c"]));
    assert_eq!(out["sent_back"][0]["workspace"], "t");
    assert!(
        out["sent_back"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("f.txt")
    );
    assert_eq!(out["remaining"], serde_json::json!([]));
    assert_eq!(read(p.join("f.txt")), "A\n");
    assert_eq!(read(p.join("c.txt")), "c\n");
    assert_eq!(task_row(p, "t")["state"], "working");
}

#[test]
fn a_conflict_stops_the_queue_until_resolved_and_continued() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "p1").join("f.txt"), "P1\n").unwrap();
    fs::write(new_ws(p, "q").join("q.txt"), "q\n").unwrap();
    fs::write(p.join("f.txt"), "ROOT\n").unwrap();

    let stopped = shadow(p, &["merge", "p1", "q"]).output().unwrap();
    assert_eq!(stopped.status.code(), Some(1));
    assert!(p.join(".shadow/merge-queue.json").exists());
    assert!(!p.join("q.txt").exists());

    fs::write(p.join(".shadow/staging/p1/f.txt"), "RESOLVED\n").unwrap();
    let done = json_out(p, &["merge", "--continue", "--json"], 0);
    assert_eq!(done["merged"], serde_json::json!(["p1", "q"]));
    assert!(!p.join(".shadow/merge-queue.json").exists());
    assert_eq!(read(p.join("f.txt")), "RESOLVED\n");
    assert_eq!(read(p.join("q.txt")), "q\n");
}

#[test]
fn abort_keeps_the_merges_already_done_and_a_queue_refuses_others() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "a").join("a.txt"), "a\n").unwrap();
    fs::write(new_ws(p, "p1").join("f.txt"), "P1\n").unwrap();
    fs::write(new_ws(p, "c").join("c.txt"), "c\n").unwrap();
    fs::write(p.join("f.txt"), "ROOT\n").unwrap();
    assert_eq!(
        shadow(p, &["merge", "a", "p1", "c"])
            .status()
            .unwrap()
            .code(),
        Some(1)
    );

    let refused = shadow(p, &["merge", "c"]).output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("in progress"));

    assert!(shadow(p, &["merge", "--abort"]).status().unwrap().success());
    assert!(!p.join(".shadow/merge-queue.json").exists());
    assert_eq!(read(p.join("a.txt")), "a\n");
    assert!(!p.join("c.txt").exists());
    assert_eq!(read(p.join("f.txt")), "ROOT\n");
}

#[test]
fn a_bad_name_in_a_merge_queue_merges_nothing() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "a").join("a.txt"), "changed\n").unwrap();

    let out = shadow(p, &["merge", "a", "nosuch"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(read(p.join("a.txt")), "a\n");
    assert!(!p.join(".shadow/merge-queue.json").exists());
}

/// A check that passes when `word` is in `f.txt` of the folder it runs in.
fn finds_word(word: &str) -> String {
    if cfg!(windows) {
        format!("findstr /C:{word} f.txt")
    } else {
        format!("grep -q {word} f.txt")
    }
}

/// No check copy is left behind, as a workspace or as a folder.
fn assert_no_check_copies(p: &Path) {
    let out = shadow(p, &["status", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|r| !r["name"].as_str().unwrap().starts_with("check-"))
    );
    let folders = fs::read_dir(p.join(".shadow-workspaces"))
        .into_iter()
        .flatten()
        .flatten();
    assert!(
        folders
            .into_iter()
            .all(|e| !e.file_name().to_string_lossy().starts_with("check-"))
    );
}

#[test]
fn a_passing_check_sees_the_merged_files_and_merges() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "a").join("f.txt"), "MERGED\n").unwrap();

    let out = json_out(
        p,
        &["merge", "a", "--check", &finds_word("MERGED"), "--json"],
        0,
    );
    assert_eq!(out["check"]["passed"], true);
    assert_eq!(read(p.join("f.txt")), "MERGED\n");
    assert_no_check_copies(p);

    // The check copy is not work to undo: the merge itself is.
    assert!(shadow(p, &["undo"]).status().unwrap().success());
    assert_eq!(read(p.join("f.txt")), "base\n");
}

#[test]
fn other_commands_run_while_a_check_runs() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "a").join("f.txt"), "MERGED\n").unwrap();
    let slow = if cfg!(windows) {
        "ping -n 5 127.0.0.1 >nul"
    } else {
        "sleep 4"
    };
    let mut merge = shadow(p, &["merge", "a", "--check", slow]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let started = std::time::Instant::now();
    assert!(shadow(p, &["status"]).output().unwrap().status.success());
    let waited = started.elapsed();
    assert!(merge.wait().unwrap().success());
    assert!(
        waited < std::time::Duration::from_secs(2),
        "status waited {waited:?}"
    );
    assert_eq!(read(p.join("f.txt")), "MERGED\n");
}

#[test]
fn a_failing_check_merges_nothing_and_sends_the_task_back() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    promoted_task(p, "t", "f.txt", "TASK\n");
    approve_task(p, "t");

    let out = shadow(p, &["merge", "t", "--check", "exit 3", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (
            report["check"]["passed"].as_bool(),
            report["check"]["exit_code"].as_i64()
        ),
        (Some(false), Some(3))
    );
    assert_eq!(read(p.join("f.txt")), "base\n");
    assert_eq!(task_row(p, "t")["state"], "working");
    assert_no_check_copies(p);
}

#[test]
fn a_failing_check_stops_a_plain_merge_with_an_error() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "a").join("a.txt"), "a\n").unwrap();

    assert!(
        !shadow(p, &["merge", "a", "--check", "exit 2"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!p.join("a.txt").exists());
    assert_no_check_copies(p);
}

#[test]
fn a_failing_check_sends_a_queued_task_back_and_reports_the_check() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    promoted_task(p, "t", "f.txt", "TASK\n");
    approve_task(p, "t");

    let out = json_out(
        p,
        &["merge", "--approved", "--check", "exit 2", "--json"],
        0,
    );
    assert_eq!(out["merged"], serde_json::json!([]));
    assert_eq!(out["sent_back"][0]["workspace"], "t");
    assert_eq!(out["checks"][0]["passed"], false);
    assert_eq!(out["checks"][0]["exit_code"], 2);
    assert_eq!(task_row(p, "t")["state"], "working");
    assert_eq!(read(p.join("f.txt")), "base\n");
}

#[test]
fn merge_abort_with_several_names_or_approved_merges_nothing() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    fs::write(new_ws(p, "y").join("y.txt"), "y\n").unwrap();
    let out = shadow(p, &["merge", "x", "y", "--abort"]).output().unwrap();
    assert!(!out.status.success());
    let out = shadow(p, &["merge", "--approved", "--abort"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing to abort"));
    assert!(!p.join("x.txt").exists() && !p.join("y.txt").exists());
}

#[test]
fn a_queue_refuses_a_name_listed_twice_before_merging() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    let out = shadow(p, &["merge", "x", "x"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("listed twice"));
    assert!(!p.join("x.txt").exists() && !p.join(".shadow/merge-queue.json").exists());
}

#[test]
fn a_queue_skips_a_task_demoted_during_an_earlier_check() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    promoted_task(p, "t1", "t1.txt", "1\n");
    promoted_task(p, "t2", "t2.txt", "2\n");
    approve_task(p, "t1");
    approve_task(p, "t2");
    let demote = format!("{BIN} demote t2 -m found");
    let out = json_out(p, &["merge", "--approved", "--check", &demote, "--json"], 0);
    assert_eq!(out["merged"], serde_json::json!(["t1"]));
    assert_eq!(out["skipped"][0]["workspace"], "t2");
    assert!(!p.join("t2.txt").exists());
}

#[test]
fn a_reviewer_skips_a_task_whose_review_copy_name_is_too_long() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    // 49 characters: its review copy name would be 66, past the 64 limit.
    let long = "fix-login-redirect-for-expired-sessions-on-mobile";
    promoted_task(p, long, "l.txt", "l\n");
    promoted_task(p, "short", "s.txt", "s\n");
    let claimed = as_agent(p, "reviewer1", &["claim", "--role", "reviewer", "--json"]);
    assert!(
        claimed.status.success(),
        "{}",
        String::from_utf8_lossy(&claimed.stderr)
    );
    let row: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(row["name"], "short");
}

#[test]
fn continue_skips_a_task_demoted_while_the_queue_was_stopped() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    promoted_task(p, "t2", "t2.txt", "2\n");
    approve_task(p, "t2");
    fs::write(new_ws(p, "p1").join("f.txt"), "P1\n").unwrap();
    fs::write(p.join("f.txt"), "ROOT\n").unwrap();
    let stopped = shadow(p, &["merge", "p1", "t2"]).output().unwrap();
    assert_eq!(stopped.status.code(), Some(1));
    assert!(
        shadow(p, &["demote", "t2", "-m", "found"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(p.join(".shadow/staging/p1/f.txt"), "RESOLVED\n").unwrap();
    let done = json_out(p, &["merge", "--continue", "--json"], 0);
    assert_eq!(done["merged"], serde_json::json!(["p1"]));
    assert_eq!(done["skipped"][0]["workspace"], "t2");
    assert!(!p.join("t2.txt").exists());
}

#[test]
fn a_check_that_changes_its_workspace_merges_nothing() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let ws = new_ws(p, "x");
    fs::write(ws.join("x.txt"), "x\n").unwrap();
    let cmd = format!("echo late>> {}", ws.join("late.txt").display());
    let out = shadow(p, &["merge", "x", "--check", &cmd])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("changed during the check 3 times"), "{err}");
    assert!(!p.join("x.txt").exists());
}

#[test]
fn a_project_edit_during_the_check_is_checked_again_and_kept() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let marker = scratch.path().join("ran");
    let (m, a) = (marker.display(), p.join("a.txt").display().to_string());
    let cmd = if cfg!(windows) {
        format!("if not exist {m} (echo person> {a}& echo 1> {m})")
    } else {
        format!("test -e {m} || {{ echo person > {a}; touch {m}; }}")
    };
    let out = shadow(p, &["merge", "x", "--check", &cmd])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("checking again (2/3)"), "{err}");
    assert_eq!(read(p.join("x.txt")), "x\n");
    assert_eq!(read(p.join("a.txt")).trim(), "person");
}

#[test]
fn a_project_that_keeps_changing_fails_the_check_after_three_attempts() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    fs::write(new_ws(p, "y").join("y.txt"), "y\n").unwrap();
    let cmd = format!("echo more>> {}", p.join("a.txt").display());
    for names in [&["x"][..], &["x", "y"]] {
        let out = shadow(p, &[&["merge"], names, &["--check", &cmd]].concat())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(err.contains("checking again (3/3)"), "{err}");
        assert!(
            err.contains("3 times; nothing was merged; run the merge again"),
            "{err}"
        );
        assert!(!p.join("x.txt").exists() && !p.join("y.txt").exists());
        assert!(!p.join(".shadow/merge-queue.json").exists());
    }
}

#[test]
fn a_failed_check_leaves_no_queue_before_the_first_merge_and_names_continue_after() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    fs::write(new_ws(p, "y").join("y.txt"), "y\n").unwrap();
    let out = shadow(p, &["merge", "x", "y", "--check", "exit 2"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("run the merge again"));
    // Passes for x, fails for y: something is merged, so the queue stays.
    let exists = if cfg!(windows) {
        "if exist y.txt exit 2"
    } else {
        "test ! -e y.txt"
    };
    let out = shadow(p, &["merge", "x", "y", "--check", exists])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("shadow merge --continue"), "{err}");
    assert!(p.join("x.txt").exists() && !p.join("y.txt").exists());
    assert!(p.join(".shadow/merge-queue.json").exists());
}

#[test]
fn sync_conflicts_in_a_task_say_to_promote() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    promoted_task(p, "t", "f.txt", "TASK\n");
    assert!(
        shadow(p, &["demote", "t", "-m", "again"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(p.join("f.txt"), "ROOT\n").unwrap();
    let out = shadow(p, &["sync", "t"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&out.stdout).contains('✓'));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("--take edited|workspace|project`), then promote"),
        "{err}"
    );
}

#[test]
fn the_queue_file_exists_before_the_first_check() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    fs::write(new_ws(p, "y").join("y.txt"), "y\n").unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let seen = scratch.path().join("seen.txt");
    let show = if cfg!(windows) { "type" } else { "cat" };
    let cmd = format!(
        "{show} {} > {}",
        p.join(".shadow").join("merge-queue.json").display(),
        seen.display()
    );
    assert!(
        shadow(p, &["merge", "x", "y", "--check", &cmd])
            .status()
            .unwrap()
            .success()
    );
    assert!(read(&seen).contains("remaining"));
}

#[test]
fn a_dry_run_refuses_a_check() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    let out = shadow(p, &["merge", "x", "--dry-run", "--check", "true"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--check does not run in a dry run"));
    assert!(!p.join("x.txt").exists());
}

#[test]
fn a_multi_line_failing_check_leaves_a_one_line_note() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    promoted_task(p, "t", "f.txt", "TASK\n");
    approve_task(p, "t");
    let out = json_out(
        p,
        &["merge", "--approved", "--check", "exit 5\nexit 6", "--json"],
        0,
    );
    let reason = out["sent_back"][0]["reason"].as_str().unwrap();
    assert!(
        !reason.contains('\n') && reason.chars().count() <= 200,
        "{reason:?}"
    );
    assert_eq!(task_row(p, "t")["state"], "working");
}

#[test]
fn a_check_does_not_see_its_own_copy_in_status() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let seen = scratch.path().join("status.json");
    let cmd = format!("{BIN} status --json > {}", seen.display());
    assert!(
        shadow(p, &["merge", "x", "--check", &cmd])
            .status()
            .unwrap()
            .success()
    );
    assert!(!read(&seen).contains("check-"));
}

#[cfg(unix)]
#[test]
fn a_check_copies_an_added_dangling_link_as_a_link() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let ws = new_ws(p, "x");
    std::os::unix::fs::symlink("missing-target", ws.join("link")).unwrap();
    let out = shadow(p, &["merge", "x", "--check", "true"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn exec_json_keeps_only_the_last_20000_characters() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let ws = new_ws(p, "dev");
    fs::write(ws.join("big.txt"), "a".repeat(30000)).unwrap();
    let mut args = vec!["exec", "dev", "--json", "--"];
    args.extend(if cfg!(windows) {
        vec!["cmd", "/C", "type big.txt"]
    } else {
        vec!["cat", "big.txt"]
    });
    let out = shadow(p, &args).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["truncated"], true);
    assert_eq!(v["stdout"].as_str().unwrap().chars().count(), 20000);
}

#[test]
fn a_usage_error_with_json_prints_one_error_object() {
    let proj = project(&[("a.txt", "a\n")]);
    let out = shadow(proj.path(), &["new", "--json"]).output().unwrap();
    assert!(!out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["error"].as_str().unwrap().contains("required"), "{v}");
    assert_eq!(v["code"], 1);
}

#[test]
fn undo_json_after_a_recovered_merge_prints_the_recovery() {
    let proj = project(&[("a.txt", "base\n"), ("b.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    for name in ["a.txt", "b.txt"] {
        fs::write(file(&ws, name), "ws\n").unwrap();
    }
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    let op = engine.db().operations().unwrap().pop().unwrap().id;
    fs::write(
        proj.path().join(format!(".shadow/undo/{op}/unfinished")),
        "",
    )
    .unwrap();
    fs::write(proj.path().join("b.txt"), "base\n").unwrap();
    drop(engine);
    let out = shadow(proj.path(), &["undo", "--json"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v, serde_json::json!({"recovered": "dev"}));
}

#[test]
fn abort_clears_a_queue_whose_first_name_is_invalid() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "x");
    let queue = p.join(".shadow/merge-queue.json");
    fs::write(
        &queue,
        r#"{"remaining":["../../x"],"force":false,"merged":[]}"#,
    )
    .unwrap();
    let out = shadow(p, &["merge", "--abort"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!queue.exists());
}

#[test]
fn the_agent_that_promotes_cannot_approve_its_own_work() {
    let proj = project(&[("f.txt", "f\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["path", "t"]).output().unwrap().stdout;
    fs::write(
        Path::new(String::from_utf8_lossy(&out).trim()).join("f.txt"),
        "work\n",
    )
    .unwrap();
    assert!(
        shadow(p, &["--agent", "alice", "promote", "t", "-m", "done"])
            .status()
            .unwrap()
            .success()
    );
    for name in ["alice", "Alice", "ALICE"] {
        assert!(
            !shadow(p, &["--agent", name, "approve", "t", "-m", "ok"])
                .status()
                .unwrap()
                .success(),
            "{name}"
        );
    }
    assert!(
        shadow(p, &["--agent", "bob", "approve", "t", "-m", "ok"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn edit_after_approval_is_not_merged() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "alice"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_of(p), "login.txt"), "fixed\n").unwrap();
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "done"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );

    fs::write(file(&dev_of(p), "login.txt"), "sneaked in\n").unwrap();
    assert!(!shadow(p, &["merge", "dev"]).status().unwrap().success());
    assert!(!p.join("login.txt").exists());

    // --force still merges the reviewed task.
    assert!(
        shadow(p, &["merge", "dev", "--force"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(p.join("login.txt")), "sneaked in\n");
}

#[test]
fn edit_during_review_stops_approve() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "alice"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_of(p), "login.txt"), "fixed\n").unwrap();
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "done"])
            .status
            .success()
    );

    fs::write(file(&dev_of(p), "login.txt"), "changed\n").unwrap();
    assert!(
        !as_agent(p, "bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    assert_eq!(task_row(p, "dev")["state"], "review");
    assert_eq!(task_row(p, "dev")["approvals"], serde_json::json!([]));
}

#[test]
fn agent_names_are_strict_and_lowercased() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--owner", "alice"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "alice", &["promote", "dev", "-m", "done"])
            .status
            .success()
    );

    for bad in ["bob ", "bo\u{0431}", "bob\u{200b}", "", "a/b"] {
        assert!(
            !as_agent(p, bad, &["approve", "dev", "-m", "ok"])
                .status
                .success(),
            "{bad:?}"
        );
    }
    // The owner cannot approve its own work under another case.
    assert!(
        !as_agent(p, "Alice", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    assert!(
        as_agent(p, "Bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    assert_eq!(task_row(p, "dev")["approvals"][0], "bob");
    // bob and BOB are one reviewer.
    assert!(
        !as_agent(p, "BOB", &["approve", "dev", "-m", "again"])
            .status
            .success()
    );
}

#[test]
fn damaged_metadata_is_an_error_not_a_panic() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "dev"]).status().unwrap().success());
    let db = p.join(".shadow/metadata.redb");
    let mut bytes = fs::read(&db).unwrap();
    for b in bytes.iter_mut().skip(64).step_by(7) {
        *b ^= 0xff;
    }
    fs::write(&db, bytes).unwrap();

    let out = shadow(p, &["status", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()), "{v}");
    assert_eq!(v["code"], 1);
}

/// The events of `shadow events <args> --json`, one per line.
fn events_of(root: &Path, args: &[&str]) -> Vec<serde_json::Value> {
    let mut full = vec!["events"];
    full.extend_from_slice(args);
    full.push("--json");
    let out = shadow(root, &full).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn events_record_promote_approve_and_merge_in_order() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let ws = shadow(proj.path(), &["path", "dev"]).output().unwrap();
    fs::write(
        Path::new(String::from_utf8_lossy(&ws.stdout).trim()).join("a.txt"),
        "b\n",
    )
    .unwrap();
    assert!(
        shadow(proj.path(), &["promote", "dev", "-m", "wrote it"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(proj.path(), "bob", &["approve", "dev", "-m", "fine"])
            .status
            .success()
    );
    assert!(
        shadow(proj.path(), &["merge", "dev"])
            .status()
            .unwrap()
            .success()
    );

    let all = events_of(proj.path(), &[]);
    let kinds: Vec<&str> = all.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    let at = |k: &str| {
        kinds
            .iter()
            .position(|x| *x == k)
            .unwrap_or_else(|| panic!("{kinds:?}"))
    };
    assert!(at("created") < at("promoted"));
    assert!(at("promoted") < at("approved"));
    assert!(at("approved") < at("merged"));
    let seqs: Vec<u64> = all.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert!(
        all.iter()
            .all(|e| !e["workspace"].as_str().unwrap().starts_with("check-"))
    );
}

#[test]
fn events_since_and_agent_filters() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["promote", "dev", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(proj.path(), "bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );

    let all = events_of(proj.path(), &[]);
    let first = all[0]["seq"].as_u64().unwrap();
    let newer = events_of(proj.path(), &["--since", &first.to_string()]);
    assert_eq!(newer.len(), all.len() - 1);
    assert!(newer.iter().all(|e| e["seq"].as_u64().unwrap() > first));

    let bob = events_of(proj.path(), &["--agent", "bob"]);
    assert!(bob.iter().any(|e| e["kind"] == "approved"));
    assert!(
        bob.iter()
            .all(|e| e["by"] == "bob" || e["workspace"] == "dev")
    );
    assert!(events_of(proj.path(), &["--agent", "carol"]).is_empty());
}

#[test]
fn events_follow_prints_a_later_event_from_another_process() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let out_path = std::env::temp_dir().join(format!("follow-{}.txt", std::process::id()));
    let mut child = shadow(proj.path(), &["events", "--follow", "--json"])
        .stdout(fs::File::create(&out_path).unwrap())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(
        shadow(proj.path(), &["new", "other", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["promote", "other", "-m", "later"])
            .status()
            .unwrap()
            .success()
    );
    let start = std::time::Instant::now();
    let seen = loop {
        let text = fs::read_to_string(&out_path).unwrap_or_default();
        if text.contains("\"kind\":\"promoted\"")
            || start.elapsed() > std::time::Duration::from_secs(20)
        {
            break text;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = fs::remove_file(&out_path);
    assert!(seen.contains("\"kind\":\"promoted\""), "{seen}");
    assert!(seen.contains("\"workspace\":\"other\""), "{seen}");
}

#[test]
fn check_copies_leave_no_events() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["promote", "dev", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(proj.path(), "bob", &["approve", "dev", "-m", "ok"])
            .status
            .success()
    );
    shadow(proj.path(), &["merge", "dev", "--check", "exit 3"])
        .output()
        .unwrap();
    let after = events_of(proj.path(), &[]);
    assert!(after.iter().any(|e| e["kind"] == "demoted"));
    assert!(
        after
            .iter()
            .all(|e| !e["workspace"].as_str().unwrap().starts_with("check-"))
    );
}

/// The `status --json` rows, with `extra` arguments such as `--tag ui`.
fn status_rows(root: &Path, extra: &[&str]) -> Vec<serde_json::Value> {
    let mut args = vec!["status", "--json"];
    args.extend_from_slice(extra);
    let out = shadow(root, &args).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The path of workspace `name`, from `shadow path`.
fn ws_path(root: &Path, name: &str) -> PathBuf {
    let out = shadow(root, &["path", name]).output().unwrap();
    PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
}

#[test]
fn only_the_leader_or_the_chief_merges_a_led_task() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "t1", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(ws_path(proj.path(), "t1").join("a.txt"), "b\n").unwrap();
    assert!(
        shadow(proj.path(), &["promote", "t1", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(proj.path(), "bob", &["approve", "t1", "-m", "ok"])
            .status
            .success()
    );

    let row = status_rows(proj.path(), &[])
        .into_iter()
        .find(|r| r["name"] == "t1")
        .unwrap();
    assert_eq!(row["leader"], "l1");
    let shown = shadow(proj.path(), &["status"]).output().unwrap();
    assert!(String::from_utf8_lossy(&shown.stdout).contains("lead: l1"));
    assert!(!events_of(proj.path(), &["--leader", "l1"]).is_empty());

    let other = as_agent(proj.path(), "l2", &["merge", "t1"]);
    assert!(!other.status.success());
    assert!(String::from_utf8_lossy(&other.stderr).contains("led by 'l1'"));
    assert!(
        shadow(proj.path(), &["--chief", "merge", "t1"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(proj.path().join("a.txt")), "b\n");
}

#[test]
fn approved_queue_takes_only_the_leaders_tasks() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    assert!(
        shadow(proj.path(), &["new", "ta", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["new", "tb", "--task", "--agent", "l2"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(ws_path(proj.path(), "ta").join("a.txt"), "A\n").unwrap();
    fs::write(ws_path(proj.path(), "tb").join("b.txt"), "B\n").unwrap();
    for name in ["ta", "tb"] {
        assert!(
            shadow(proj.path(), &["promote", name, "-m", "x"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            as_agent(proj.path(), "bob", &["approve", name, "-m", "ok"])
                .status
                .success()
        );
    }
    assert!(
        as_agent(proj.path(), "l1", &["merge", "--approved"])
            .status
            .success()
    );
    assert_eq!(read(proj.path().join("a.txt")), "A\n");
    assert_eq!(read(proj.path().join("b.txt")), "b\n");
    let tb = status_rows(proj.path(), &[])
        .into_iter()
        .find(|r| r["name"] == "tb")
        .unwrap();
    assert_eq!(tb["state"], "approved");
}

#[test]
fn claim_with_a_tag_gets_only_tagged_tasks() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "u1", "--task", "--tag", "UI"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(proj.path(), &["new", "t2", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let rows = status_rows(proj.path(), &["--tag", "ui"]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "u1");
    assert_eq!(rows[0]["tags"], serde_json::json!(["ui"]));

    let claimed = as_agent(proj.path(), "w1", &["claim", "--tag", "ui", "--json"]);
    assert!(claimed.status.success());
    let v: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(v["name"], "u1");
    let none = as_agent(proj.path(), "w2", &["claim", "--tag", "ui", "--json"]);
    assert_eq!(none.status.code(), Some(3));
}

#[test]
fn claim_by_name_takes_only_that_task_if_it_is_open() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for name in ["t-one", "t-two"] {
        assert!(
            shadow(p, &["new", name, "--task"])
                .status()
                .unwrap()
                .success()
        );
    }
    let claim = |agent: &str| {
        shadow(p, &["claim", "t-two", "--agent", agent, "--json"])
            .output()
            .unwrap()
    };
    let got = claim("w1");
    assert!(got.status.success());
    assert!(String::from_utf8_lossy(&got.stdout).contains("t-two"));
    let taken = claim("w2");
    assert_eq!(taken.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&taken.stdout).contains("cannot be claimed"));
}

#[test]
fn step_messages_have_aliases() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for args in [
        &["new", "dev", "--task", "--owner", "w1"][..],
        &["promote", "dev", "--summary", "s", "--agent", "w1"],
        &["demote", "dev", "--note", "n", "--agent", "r1"],
        &["promote", "dev", "--summary", "s", "--agent", "w1"],
        &["approve", "dev", "--note", "n", "--agent", "r1"],
    ] {
        let out = shadow(p, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
}

#[test]
fn tags_are_checked_and_capped() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        !shadow(proj.path(), &["new", "bad", "--task", "--tag", "two words"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        !shadow(
            proj.path(),
            &["new", "bad", "--task", "--tag", &"x".repeat(31)]
        )
        .status()
        .unwrap()
        .success()
    );
    let mut args = vec!["new", "many", "--task"];
    let tags: Vec<String> = (0..11).map(|i| format!("t{i}")).collect();
    for t in &tags {
        args.push("--tag");
        args.push(t);
    }
    assert!(!shadow(proj.path(), &args).status().unwrap().success());
    assert!(
        shadow(proj.path(), &["new", "ok", "--task", "--tag", "good-1"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        !shadow(proj.path(), &["tag", "ok", "--add", "bad!"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        shadow(
            proj.path(),
            &["tag", "ok", "--add", "more", "--remove", "good-1"]
        )
        .status()
        .unwrap()
        .success()
    );
    let row = status_rows(proj.path(), &[])
        .into_iter()
        .find(|r| r["name"] == "ok")
        .unwrap();
    assert_eq!(row["tags"], serde_json::json!(["more"]));
}

#[test]
fn reassign_with_lead_moves_a_task_to_another_leader() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "t3", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(ws_path(proj.path(), "t3").join("a.txt"), "c\n").unwrap();
    assert!(
        shadow(proj.path(), &["promote", "t3", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(proj.path(), "bob", &["approve", "t3", "-m", "ok"])
            .status
            .success()
    );
    assert!(
        as_agent(proj.path(), "l1", &["reassign", "t3", "w9", "--lead", "l2"])
            .status
            .success()
    );
    let row = status_rows(proj.path(), &[])
        .into_iter()
        .find(|r| r["name"] == "t3")
        .unwrap();
    assert_eq!(row["leader"], "l2");
    assert!(
        !as_agent(proj.path(), "l1", &["merge", "t3"])
            .status
            .success()
    );
    assert!(
        as_agent(proj.path(), "l2", &["merge", "t3"])
            .status
            .success()
    );
    assert_eq!(read(proj.path().join("a.txt")), "c\n");
}

#[test]
fn revert_is_refused_when_the_undo_data_is_gone() {
    let proj = project(&[("f.txt", "one\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "a"]).status().unwrap().success());
    fs::write(file(&dev_named(p, "a"), "f.txt"), "ONE\n").unwrap();
    fs::write(file(&dev_named(p, "a"), "new.txt"), "n\n").unwrap();
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());
    fs::remove_dir_all(p.join(".shadow/undo")).unwrap();

    let out = shadow(p, &["revert", "a"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("kept no merged files"));
    assert_eq!(read(p.join("f.txt")), "ONE\n");
    assert_eq!(read(p.join("new.txt")), "n\n");
}

#[test]
fn a_leftover_revert_or_check_copy_is_removed_on_the_next_open() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["init"]).status().unwrap().success());
    let junk = p.join(".shadow-workspaces/revert-x-00000000");
    fs::create_dir_all(&junk).unwrap();
    let out = shadow(p, &["status"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!junk.exists());
}

#[test]
fn a_failed_queue_check_writes_check_failed_and_sent_back() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "dev"), "a.txt"), "b\n").unwrap();
    assert!(
        shadow(p, &["promote", "dev", "-m", "wrote it"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "fine"])
            .status
            .success()
    );
    let _ = shadow(p, &["merge", "--approved", "--check", "exit 3"])
        .output()
        .unwrap();

    let all = events_of(p, &[]);
    let kinds: Vec<&str> = all.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"sent_back"), "{kinds:?}");
    let failed = all
        .iter()
        .find(|e| e["kind"] == "check_failed")
        .unwrap_or_else(|| panic!("{kinds:?}"));
    assert!(failed.to_string().contains("exited 3"), "{failed}");
    assert_eq!(read(p.join("a.txt")), "a\n");
}

#[test]
fn a_caller_without_an_agent_acts_as_the_chief_for_a_led_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "t1"), "a.txt"), "b\n").unwrap();
    assert!(
        shadow(p, &["promote", "t1", "-m", "x"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "t1", "-m", "ok"])
            .status
            .success()
    );
    assert!(shadow(p, &["merge", "t1"]).status().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "b\n");
}

#[test]
fn two_readers_see_the_same_event_sequence() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let first = events_of(p, &["--since", "0"]);
    let second = events_of(p, &["--since", "0"]);
    assert!(!first.is_empty());
    assert_eq!(first, second);
}

#[test]
fn events_since_the_largest_number_is_empty() {
    let proj = project(&[("a.txt", "a\n")]);
    assert!(
        shadow(proj.path(), &["new", "dev"])
            .status()
            .unwrap()
            .success()
    );
    assert!(events_of(proj.path(), &["--since", "18446744073709551615"]).is_empty());
}

#[test]
fn a_wait_sees_a_promotion_made_by_another_process() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "dev"), "a.txt"), "b\n").unwrap();
    let waiting = shadow(p, &["wait", "dev", "--timeout", "120s", "--json"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert!(
        shadow(p, &["promote", "dev", "-m", "done"])
            .status()
            .unwrap()
            .success()
    );
    let out = waiting.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("review"));
}

#[test]
fn a_dropped_task_still_matches_its_owner_in_events() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(as_agent(p, "bob", &["claim"]).status.success());
    assert!(shadow(p, &["drop", "t1"]).status().unwrap().success());
    let bob = events_of(p, &["--agent", "bob"]);
    assert!(
        bob.iter()
            .any(|e| e["kind"] == "dropped" && e["workspace"] == "t1"),
        "{bob:?}"
    );
}

#[test]
fn events_name_the_agent_that_ran_each_command() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "dev"]).status().unwrap().success());
    assert!(shadow(p, &["new", "old"]).status().unwrap().success());
    assert!(
        as_agent(p, "bob", &["tag", "dev", "--add", "ui"])
            .status
            .success()
    );
    assert!(as_agent(p, "bob", &["drop", "old"]).status.success());
    let bob = events_of(p, &["--agent", "bob"]);
    assert!(
        bob.iter()
            .any(|e| e["kind"] == "tagged" && e["workspace"] == "dev"),
        "{bob:?}"
    );
    assert!(
        bob.iter()
            .any(|e| e["kind"] == "dropped" && e["by"] == "bob"),
        "{bob:?}"
    );
}

#[test]
fn event_text_is_one_line_and_at_most_2_kib() {
    let proj = project(&[("a.txt", "a\n")]);
    let scratch = tempfile::tempdir().unwrap();
    let brief = scratch.path().join("brief.md");
    fs::write(
        &brief,
        format!("first\nsecond\u{1b}[31m {}", "x".repeat(60 * 1024)),
    )
    .unwrap();
    let brief = brief.display().to_string();
    assert!(
        shadow(
            proj.path(),
            &["new", "dev", "--task", "--brief-file", &brief]
        )
        .status()
        .unwrap()
        .success()
    );
    let created = events_of(proj.path(), &["--workspace", "dev"]);
    let text = created[0]["text"].as_str().unwrap();
    assert!(text.starts_with("first second"), "{text}");
    assert!(!text.contains('\n') && !text.contains('\u{1b}'), "{text:?}");
    assert!(text.len() <= 2048, "{}", text.len());
}

#[test]
fn undo_of_a_drop_and_a_tag_write_events() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "dev"]).status().unwrap().success());
    assert!(
        shadow(p, &["tag", "dev", "--add", "ui"])
            .status()
            .unwrap()
            .success()
    );
    assert!(shadow(p, &["drop", "dev"]).status().unwrap().success());
    assert!(shadow(p, &["undo"]).status().unwrap().success());
    let all = events_of(p, &["--workspace", "dev"]);
    let kinds: Vec<&str> = all.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"tagged"), "{kinds:?}");
    assert!(kinds.contains(&"dropped"), "{kinds:?}");
    assert!(kinds.contains(&"undone"), "{kinds:?}");
}

#[test]
fn a_queue_send_back_writes_only_sent_back() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "dev"), "a.txt"), "b\n").unwrap();
    assert!(
        shadow(p, &["promote", "dev", "-m", "wrote it"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        as_agent(p, "bob", &["approve", "dev", "-m", "fine"])
            .status
            .success()
    );
    let _ = shadow(p, &["merge", "--approved", "--check", "exit 3"])
        .output()
        .unwrap();
    let kinds: Vec<String> = events_of(p, &["--workspace", "dev"])
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| *k == "sent_back").count(),
        1,
        "{kinds:?}"
    );
    assert!(!kinds.iter().any(|k| k == "demoted"), "{kinds:?}");
}

#[test]
fn default_events_are_the_last_twenty_for_the_filter() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "dev"]).status().unwrap().success());
    for i in 0..25 {
        assert!(
            shadow(p, &["new", &format!("w{i}")])
                .status()
                .unwrap()
                .success()
        );
    }
    let dev = events_of(p, &["--workspace", "dev"]);
    assert_eq!(dev.len(), 1, "{dev:?}");
}

#[test]
fn an_empty_agent_name_is_an_error() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let out = shadow(p, &["--agent", "", "new", "x"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("the agent name is empty"));
    let out = shadow(p, &["new", "y"])
        .env("SHADOW_AGENT", "")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("the agent name is empty"));
}

#[test]
fn undo_of_a_led_task_needs_its_leader() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!as_agent(p, "bob", &["undo"]).status.success());
    assert!(as_agent(p, "l1", &["undo"]).status.success());
}

#[test]
fn sync_of_a_led_task_needs_its_leader() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    assert!(!as_agent(p, "bob", &["sync", "t1"]).status.success());
}

#[test]
fn a_worker_syncs_and_resolves_its_own_led_task() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    assert!(as_agent(p, "w1", &["claim"]).status.success());
    let out = as_agent(p, "w1", &["sync", "t1"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = as_agent(p, "w1", &["resolve", "t1", "a.txt", "--take", "project"]);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("led by"));
}

#[test]
fn tags_given_to_new_are_deduplicated_ignoring_case() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(
            p,
            &[
                "new", "dev", "--task", "--tag", "ui", "--tag", "UI", "--tag", "ui"
            ]
        )
        .status()
        .unwrap()
        .success()
    );
    assert_eq!(dev_named(p, "dev").tags, vec!["ui".to_string()]);
}

#[test]
fn a_sync_conflict_is_listed_and_resolved_with_take() {
    let proj = project(&[("a.txt", "base\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(file(&dev_named(p, "dev"), "a.txt"), "ws\n").unwrap();
    fs::write(p.join("a.txt"), "root\n").unwrap();
    assert!(!shadow(p, &["sync", "dev"]).status().unwrap().success());

    let out = shadow(p, &["conflicts", "dev", "--json"]).output().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "sync" && r["path"] == "a.txt"),
        "{rows}"
    );
    assert!(
        shadow(p, &["resolve", "dev", "a.txt", "--take", "workspace"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(file(&dev_named(p, "dev"), "a.txt")), "ws\n");
    assert!(
        shadow(p, &["promote", "dev", "-m", "done"])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn resolve_take_edited_keeps_the_hand_merge_and_refuses_markers() {
    let proj = project(&[("a.txt", "base\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let ws_file = file(&dev_named(p, "dev"), "a.txt");
    fs::write(&ws_file, "ws\n").unwrap();
    fs::write(p.join("a.txt"), "root\n").unwrap();
    assert!(!shadow(p, &["sync", "dev"]).status().unwrap().success());

    let args = ["resolve", "dev", "a.txt", "--take", "edited"];
    let out = shadow(p, &args).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("line 1"));
    fs::write(&ws_file, "root and ws\n").unwrap();
    assert!(shadow(p, &args).status().unwrap().success());
    assert_eq!(read(&ws_file), "root and ws\n");
    let merge = ["merge", "dev", "--force"];
    assert!(shadow(p, &merge).status().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "root and ws\n");
}

#[test]
fn take_edited_does_not_report_success_for_an_untouched_binary_conflict() {
    let dir = project(&[("a.txt", "one\n")]);
    let root = dir.path();
    assert!(shadow(root, &["init"]).status().unwrap().success());
    fs::write(root.join("b.bin"), [0u8, 1]).unwrap();
    assert!(shadow(root, &["new", "w"]).status().unwrap().success());
    fs::write(file(&dev_named(root, "w"), "b.bin"), [0u8, 2]).unwrap();
    fs::write(root.join("b.bin"), [0u8, 3]).unwrap();
    assert!(!shadow(root, &["merge", "w"]).status().unwrap().success());
    let out = shadow(root, &["resolve", "w", "b.bin", "--take", "edited"])
        .output()
        .unwrap();
    if out.status.success() {
        let merge = shadow(root, &["merge", "w"]).output().unwrap();
        assert!(
            merge.status.success(),
            "resolve said '{}' but: {}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&merge.stderr)
        );
    }
    // The staged file already holds w's version: taking it must still settle the conflict.
    let take = ["resolve", "w", "b.bin", "--take", "w"];
    assert!(shadow(root, &take).status().unwrap().success());
    assert!(shadow(root, &["merge", "w"]).status().unwrap().success());
    assert_eq!(fs::read(root.join("b.bin")).unwrap(), [0u8, 2]);
}

#[test]
fn undoing_a_revert_does_not_bring_back_its_copy() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(shadow(p, &["new", "dev"]).status().unwrap().success());
    fs::write(file(&dev_named(p, "dev"), "a.txt"), "b\n").unwrap();
    assert!(shadow(p, &["merge", "dev"]).status().unwrap().success());
    assert!(shadow(p, &["revert", "dev"]).status().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "a\n");
    assert!(shadow(p, &["undo"]).status().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "b\n");
    let leftovers: Vec<String> = fs::read_dir(p.join(".shadow-workspaces"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("revert-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn status_keeps_the_name_column_to_the_name() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task", "--tag", "ui", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let row = lines
        .iter()
        .position(|l| l.starts_with("dev"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        !lines[row].contains("lead:") && !lines[row].contains("tags:"),
        "{text}"
    );
    let notes = lines[row + 1];
    assert!(notes.starts_with("  "), "{text}");
    assert!(
        notes.contains("lead: l1") && notes.contains("tags: ui"),
        "{text}"
    );
}

#[test]
fn status_shows_the_state_of_a_task_and_active_or_idle_otherwise() {
    let proj = project(&[("a.txt", "one\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "job", "--task"])
            .status()
            .unwrap()
            .success()
    );
    assert!(shadow(p, &["new", "plain"]).status().unwrap().success());
    let out = shadow(p, &["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let column = |name: &str| {
        let row = text.lines().find(|l| l.starts_with(name)).unwrap();
        row.split_whitespace().nth(1).unwrap().to_string()
    };
    assert_eq!(column("job"), "working", "{text}");
    assert!(
        ["active", "idle"].contains(&column("plain").as_str()),
        "{text}"
    );
}

#[test]
fn abort_and_resolve_of_a_led_task_need_its_leader() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task", "--agent", "l1"])
            .status()
            .unwrap()
            .success()
    );
    let out = as_agent(p, "bob", &["merge", "t1", "--abort"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("led by 'l1'"));
    let out = as_agent(p, "bob", &["resolve", "t1", "a.txt", "--take", "project"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("led by 'l1'"));
}

#[test]
fn a_claim_succeeds_when_the_event_number_cannot_be_published() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t1", "--task"])
            .status()
            .unwrap()
            .success()
    );
    // A directory where events.seq goes makes every publish fail.
    fs::remove_file(p.join(".shadow/events.seq")).unwrap();
    fs::create_dir(p.join(".shadow/events.seq")).unwrap();
    let out = as_agent(p, "alice", &["claim"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(task_row(p, "t1")["owner"], "alice");
}

#[test]
fn a_merge_without_merged_files_cannot_be_reverted() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("f.txt"), "T1\n").unwrap();
    assert!(shadow(p, &["merge", "x"]).status().unwrap().success());
    forget_merged_files(p);
    fs::write(p.join("f.txt"), "ROOT\n").unwrap();
    let out = shadow(p, &["revert", "x"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("kept no merged files"));
    let leftover = |dir: &str| {
        fs::read_dir(p.join(dir)).is_ok_and(|d| {
            d.flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("revert-"))
        })
    };
    assert!(!leftover(".shadow/conflicts"));
    assert!(!leftover(".shadow/staging"));
}

#[test]
fn a_merge_waits_for_another_merge_instead_of_failing() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("x.txt"), "x\n").unwrap();
    let holder = fs::File::create(p.join(".shadow/merge.lock")).unwrap();
    holder.lock().unwrap();
    let mut child = shadow(p, &["merge", "x"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(child.try_wait().unwrap().is_none());
    drop(holder);
    assert!(child.wait().unwrap().success());
    assert_eq!(read(p.join("x.txt")), "x\n");
}

#[cfg(unix)]
#[test]
fn a_sync_that_fails_halfway_leaves_files_and_baseline_as_they_were() {
    use std::os::unix::fs::PermissionsExt;
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::create_dir(p.join("sub")).unwrap();
    fs::write(p.join("sub/b.txt"), "b\n").unwrap();
    let ws = new_ws(p, "t1");
    fs::write(p.join("a.txt"), "A2\n").unwrap();
    fs::write(p.join("sub/b.txt"), "B2\n").unwrap();
    let baseline = ws.join(".shadow-baseline.json");
    let before = fs::read(&baseline).unwrap();
    let sub = ws.join("sub");
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
    let out = shadow(p, &["sync", "t1"]).output().unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success());
    assert_eq!(read(ws.join("a.txt")), "a\n");
    assert_eq!(read(ws.join("sub/b.txt")), "b\n");
    assert_eq!(fs::read(&baseline).unwrap(), before);
}

#[test]
fn leftover_temp_files_are_not_project_changes() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let w = new_ws(p, "a");
    for n in [
        ".shadow-lock.99.0.tmp",
        ".shadow-baseline.json.99.0.tmp",
        ".shadow-sync-conflicts.json.99.0.tmp",
    ] {
        fs::write(w.join(n), "junk").unwrap();
    }
    fs::write(w.join("a.txt"), "A\n").unwrap();
    let d = shadow(p, &["diff", "a"]).output().unwrap();
    let out = String::from_utf8_lossy(&d.stdout).into_owned();
    assert!(!out.contains(".tmp"), "tmp shows as change: {out}");
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());
    assert!(!p.join(".shadow-lock.99.0.tmp").exists());
    assert_eq!(read(p.join("a.txt")), "A\n");
}

#[test]
fn stale_temp_leftovers_are_removed_when_the_engine_opens() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let old = p.join(".shadow-lock.99.0.tmp");
    let fresh = p.join(".shadow-baseline.json.99.1.tmp");
    fs::write(&old, "junk").unwrap();
    fs::write(&fresh, "junk").unwrap();
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(past)
        .unwrap();
    new_ws(p, "t");
    assert!(!old.exists(), "stale temp file survived");
    assert!(fresh.exists(), "recent temp file was removed");
}

#[test]
fn events_since_a_pruned_seq_say_what_was_lost() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for n in ["t1", "t2", "t3", "t4"] {
        new_ws(p, n);
    }
    let db = shadow::storage::db::Db::open(&p.join(".shadow/metadata.redb")).unwrap();
    db.prune_events(1).unwrap();
    drop(db);
    let out = shadow(p, &["events", "--since", "1", "--json"])
        .output()
        .unwrap();
    let first = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap()
        .to_string();
    let v: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(v["gap"], true, "{first}");
    assert!(v["oldest"].as_u64().unwrap() > 2, "{first}");
}

#[test]
fn a_single_merge_waits_for_a_running_queue() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let p = proj.path();
    promoted_task(p, "a", "a.txt", "A\n");
    approve_task(p, "a");
    promoted_task(p, "c", "c.txt", "C\n");
    approve_task(p, "c");
    fs::write(new_ws(p, "b").join("b.txt"), "B\n").unwrap();
    let slow = if cfg!(windows) {
        "ping -n 3 127.0.0.1 >nul"
    } else {
        "sleep 2"
    };
    let mut queue = shadow(p, &["merge", "--approved", "--check", slow])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    let single = shadow(p, &["merge", "b"]).output().unwrap();
    assert!(
        single.status.success(),
        "{}",
        String::from_utf8_lossy(&single.stderr)
    );
    assert!(queue.wait().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "A\n");
    assert_eq!(read(p.join("b.txt")), "B\n");
    assert_eq!(read(p.join("c.txt")), "C\n");
}

#[test]
fn reviewer_claim_names_its_review_copy_and_exec_and_diff_use_it() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    promoted_task(p, "t", "a.txt", "T\n");
    let claimed = as_agent(p, "r1", &["claim", "--role", "reviewer", "--json"]);
    assert!(
        claimed.status.success(),
        "{}",
        String::from_utf8_lossy(&claimed.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(v["review"], "t.review-r1");
    let path = v["path"].as_str().unwrap();
    assert!(Path::new(path).join("a.txt").exists());
    let ex = as_agent(p, "r1", &["exec", "t", "--", BIN, "--help"]);
    let err = String::from_utf8_lossy(&ex.stderr).into_owned();
    assert!(ex.status.success(), "{err}");
    assert!(
        err.contains(&format!("running in t.review-r1 ({path})")),
        "{err}"
    );
    let d = as_agent(p, "r1", &["diff", "t"]);
    assert!(d.status.success(), "{}", String::from_utf8_lossy(&d.stderr));
}

#[test]
fn workspaces_are_found_by_folder_name_and_misspellings_get_hints() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let folder = new_ws(p, "t1")
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(shadow(p, &["diff", &folder]).status().unwrap().success());
    let bad = shadow(p, &["diff", "t"]).output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("did you mean t1?"));
}

#[test]
fn list_is_an_alias_of_status() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "t1");
    assert!(shadow(p, &["list"]).status().unwrap().success());
}

#[test]
fn promote_says_what_went_in_and_who_takes_it_next() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let made = json_out(p, &["new", "t", "--task", "--json"], 0);
    fs::write(
        Path::new(made["path"].as_str().unwrap()).join("t.txt"),
        "T\n",
    )
    .unwrap();
    let out = as_agent(p, "alice", &["promote", "t", "-m", "done"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains(
            "'t' is in review: 1 file(s) (t.txt); a reviewer takes it with `shadow claim --role reviewer`"
        ),
        "{text}"
    );
}

#[test]
fn claim_says_what_it_brought_in_from_the_project() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "dev", "--task"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(p.join("b.txt"), "B2\n").unwrap();
    let out = as_agent(p, "alice", &["claim"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    assert!(
        text.contains("brought in 1 change(s) from the project: b.txt"),
        "{text}"
    );
    assert!(text.contains("use `shadow diff dev`"), "{text}");
}

#[cfg(windows)]
#[test]
fn a_busy_workspace_folder_says_to_run_the_merge_again() {
    use std::os::windows::fs::OpenOptionsExt;
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "a.txt"), "ws\n").unwrap();
    let held = fs::File::options()
        .read(true)
        .share_mode(3)
        .open(file(&ws, "a.txt"))
        .unwrap();
    let err = format!(
        "{:#}",
        conflicts::promote(&engine, "dev", false).unwrap_err()
    );
    assert!(
        err.contains("close the program using it, then run the merge again"),
        "{err}"
    );
    drop(held);
}

/// Eight lines `A1` to `H1`, with the given lines replaced.
fn lines_with(changes: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = "A1 B1 C1 D1 E1 F1 G1 H1"
        .split(' ')
        .map(String::from)
        .collect();
    for (i, text) in changes {
        lines[*i] = text.to_string();
    }
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// Merge `a` (line A) and then `b` (line H) into the project, so `a` is an older merge.
fn merge_a_then_b(p: &Path) {
    promoted_task(p, "a", "calc.txt", &lines_with(&[(0, "A2")]));
    approve_task(p, "a");
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());
    promoted_task(p, "b", "calc.txt", &lines_with(&[(0, "A2"), (7, "H2")]));
    approve_task(p, "b");
    assert!(shadow(p, &["merge", "b"]).status().unwrap().success());
}

#[test]
fn revert_of_an_older_merge_is_three_way_and_keeps_later_work() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    merge_a_then_b(p);
    let out = shadow(p, &["revert", "a"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read(p.join("calc.txt")), lines_with(&[(7, "H2")]));
}

#[test]
fn revert_that_overlaps_a_later_edit_conflicts_and_changes_nothing_until_resolved() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    promoted_task(p, "a", "calc.txt", &lines_with(&[(0, "A2")]));
    approve_task(p, "a");
    assert!(shadow(p, &["merge", "a"]).status().unwrap().success());
    promoted_task(p, "c", "calc.txt", &lines_with(&[(0, "C")]));
    approve_task(p, "c");
    assert!(shadow(p, &["merge", "c"]).status().unwrap().success());

    let out = shadow(p, &["revert", "a"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("conflicts with the project"), "{err}");
    assert_eq!(read(p.join("calc.txt")), lines_with(&[(0, "C")]));

    let start = err.find("shadow conflicts ").unwrap() + "shadow conflicts ".len();
    let copy: String = err
        .get(start..)
        .unwrap()
        .chars()
        .take_while(|c| *c != '`')
        .collect();
    assert_eq!(copy, "revert-a", "{err}");
    let take = shadow(p, &["resolve", &copy, "calc.txt", "--take", &copy])
        .output()
        .unwrap();
    assert!(
        take.status.success(),
        "{}",
        String::from_utf8_lossy(&take.stderr)
    );
    assert!(shadow(p, &["merge", &copy]).status().unwrap().success());
    assert_eq!(read(p.join("calc.txt")), lines_with(&[]));
}

#[test]
fn undo_right_after_a_three_way_revert_restores_the_project() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    merge_a_then_b(p);
    assert!(shadow(p, &["revert", "a"]).status().unwrap().success());
    assert!(shadow(p, &["undo"]).status().unwrap().success());
    assert_eq!(
        read(p.join("calc.txt")),
        lines_with(&[(0, "A2"), (7, "H2")])
    );
}

#[test]
fn revert_of_queued_merges_in_reverse_order_restores_the_project() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    fs::write(new_ws(p, "a").join("calc.txt"), lines_with(&[(0, "A2")])).unwrap();
    fs::write(new_ws(p, "b").join("calc.txt"), lines_with(&[(7, "H2")])).unwrap();
    assert!(shadow(p, &["merge", "a", "b"]).status().unwrap().success());
    assert_eq!(
        read(p.join("calc.txt")),
        lines_with(&[(0, "A2"), (7, "H2")])
    );
    assert!(shadow(p, &["revert", "b"]).status().unwrap().success());
    assert_eq!(read(p.join("calc.txt")), lines_with(&[(0, "A2")]));
    assert!(shadow(p, &["revert", "a"]).status().unwrap().success());
    assert_eq!(read(p.join("calc.txt")), base);
}

#[test]
fn revert_of_a_forced_merge_is_three_way() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    let made = json_out(p, &["new", "a", "--task", "--json"], 0);
    fs::write(
        Path::new(made["path"].as_str().unwrap()).join("calc.txt"),
        lines_with(&[(0, "A2")]),
    )
    .unwrap();
    assert!(
        shadow(p, &["merge", "a", "--force"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        new_ws(p, "later").join("calc.txt"),
        lines_with(&[(7, "H2")]),
    )
    .unwrap();
    assert!(shadow(p, &["merge", "later"]).status().unwrap().success());
    let out = shadow(p, &["revert", "a"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read(p.join("calc.txt")), lines_with(&[(7, "H2")]));
}

#[test]
fn revert_of_a_stacked_merge_is_three_way() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    let parent = new_ws(p, "parent");
    let child = PathBuf::from(
        json_out(p, &["new", "child", "--parent", "parent", "--json"], 0)["path"]
            .as_str()
            .unwrap(),
    );
    fs::write(child.join("calc.txt"), lines_with(&[(7, "H2")])).unwrap();
    assert!(parent.exists());
    let before = read(p.join("calc.txt"));
    assert!(shadow(p, &["merge", "child"]).status().unwrap().success());
    fs::write(
        new_ws(p, "later").join("calc.txt"),
        before.replace("B1", "B2"),
    )
    .unwrap();
    assert!(shadow(p, &["merge", "later"]).status().unwrap().success());
    assert!(shadow(p, &["revert", "child"]).status().unwrap().success());
    assert_eq!(read(p.join("calc.txt")), before.replace("B1", "B2"));
}

/// Make every merge so far look like one from before merged files were stored.
fn forget_merged_files(p: &Path) {
    for entry in fs::read_dir(p.join(".shadow/undo")).unwrap().flatten() {
        let _ = fs::remove_dir_all(entry.path().join("merged"));
    }
}

/// The folder of workspace `name` (named `<name>_<uuid>`).
fn ws_folder(p: &Path, name: &str) -> PathBuf {
    fs::read_dir(p.join(".shadow-workspaces"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|f| {
            f.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{name}_"))
        })
        .unwrap()
}

#[test]
fn revert_of_a_merge_out_brings_deleted_files_back() {
    let proj = project(&[("a.txt", "a\n"), ("gone.txt", "keep me\n")]);
    let p = proj.path();
    fs::remove_file(new_ws(p, "x").join("gone.txt")).unwrap();
    fs::write(new_ws(p, "y").join("a.txt"), "Y\n").unwrap();
    assert!(
        shadow(p, &["merge", "x", "y", "--out", "z"])
            .status()
            .unwrap()
            .success()
    );
    let z = ws_folder(p, "z");
    assert!(!z.join("gone.txt").exists());
    assert!(shadow(p, &["revert", "z"]).status().unwrap().success());
    assert_eq!(read(z.join("gone.txt")), "keep me\n");
    assert_eq!(read(z.join("a.txt")), "a\n");
}

#[test]
fn revert_of_a_merge_out_works_inside_the_target_and_refuses_overlaps() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("a.txt"), "X\n").unwrap();
    fs::write(new_ws(p, "y").join("b.txt"), "Y\n").unwrap();
    assert!(
        shadow(p, &["merge", "x", "y", "--out", "z"])
            .status()
            .unwrap()
            .success()
    );
    let z = ws_folder(p, "z");
    fs::write(z.join("a.txt"), "Q\n").unwrap();
    let out = shadow(p, &["revert", "z"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("cannot revert in 'z'") && err.contains("a.txt"),
        "{err}"
    );
    assert_eq!(read(z.join("a.txt")), "Q\n");

    fs::write(z.join("a.txt"), "X\n").unwrap();
    assert!(shadow(p, &["revert", "z"]).status().unwrap().success());
    assert_eq!(read(z.join("a.txt")), "a\n");
    assert_eq!(read(z.join("b.txt")), "b\n");
    assert_eq!(read(p.join("a.txt")), "a\n");
}

#[test]
fn revert_sync_keeps_later_edits_and_refuses_overlaps() {
    let base = lines_with(&[]);
    let proj = project(&[("calc.txt", base.as_str())]);
    let p = proj.path();
    let dev = new_ws(p, "dev");
    fs::write(p.join("calc.txt"), lines_with(&[(0, "A2")])).unwrap();
    assert!(shadow(p, &["sync", "dev"]).status().unwrap().success());
    fs::write(dev.join("calc.txt"), lines_with(&[(0, "Z"), (7, "H2")])).unwrap();
    let out = shadow(p, &["revert", "dev", "--sync"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("calc.txt"), "{err}");
    assert_eq!(
        read(dev.join("calc.txt")),
        lines_with(&[(0, "Z"), (7, "H2")])
    );

    fs::write(dev.join("calc.txt"), lines_with(&[(0, "A2"), (7, "H2")])).unwrap();
    assert!(
        shadow(p, &["revert", "dev", "--sync"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(dev.join("calc.txt")), lines_with(&[(7, "H2")]));
}

#[test]
fn revert_op_refuses_an_operation_that_wrote_no_files() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "x");
    let ops = json_out(p, &["log", "--ops", "--json"], 0);
    let id = ops[0]["id"].as_str().unwrap().to_string();
    let out = shadow(p, &["revert", "--op", &format!("{id:.8}")])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(err.contains("wrote no files"), "{err}");
}

#[test]
fn reverting_a_revert_by_op_puts_the_change_back() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let made = json_out(p, &["new", "a", "--task", "--json"], 0);
    fs::write(
        Path::new(made["path"].as_str().unwrap()).join("a.txt"),
        "A2\n",
    )
    .unwrap();
    assert!(
        shadow(p, &["merge", "a", "--force"])
            .status()
            .unwrap()
            .success()
    );
    assert!(shadow(p, &["revert", "a"]).status().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "a\n");
    let ops = json_out(p, &["log", "--ops", "--json"], 0);
    let id = ops
        .as_array()
        .unwrap()
        .iter()
        .find(|o| {
            o["details"]
                .as_str()
                .is_some_and(|d| d.contains("revert-a"))
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        shadow(p, &["revert", "--op", &id])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(p.join("a.txt")), "A2\n");
}

#[test]
fn a_conflicting_revert_names_its_copy_in_json() {
    let proj = project(&[("f.txt", "base\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "x").join("f.txt"), "T1\n").unwrap();
    assert!(shadow(p, &["merge", "x"]).status().unwrap().success());
    fs::write(p.join("f.txt"), "ROOT\n").unwrap();
    let out = shadow(p, &["revert", "x", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["conflict_workspace"], "revert-x");
}

#[test]
fn case_only_rename_reverts() {
    let proj = project(&[("Foo.txt", "foo\n"), ("o.txt", "o\n")]);
    let p = proj.path();
    let w = new_ws(p, "t");
    fs::rename(w.join("Foo.txt"), w.join("foo_tmp")).unwrap();
    fs::rename(w.join("foo_tmp"), w.join("foo.txt")).unwrap();
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    let names = || {
        let mut v: Vec<String> = fs::read_dir(p)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.to_lowercase() == "foo.txt")
            .collect();
        v.sort();
        v
    };
    assert_eq!(names(), ["foo.txt"], "merge");
    assert!(shadow(p, &["revert", "t"]).status().unwrap().success());
    assert_eq!(names(), ["Foo.txt"], "revert");
    assert_eq!(read(p.join("Foo.txt")), "foo\n");
}

#[test]
fn an_exact_name_beats_a_folder_name_split() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "dup");
    new_ws(p, "dup_0f0f0f0f-1111-2222-3333-444444444444");
    let out = shadow(p, &["path", "dup_0f0f0f0f-1111-2222-3333-444444444444"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_not_found_hint_hides_internal_copies() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "chocolate");
    let w = new_ws(p, "t");
    fs::write(w.join("a.txt"), "b\n").unwrap();
    #[cfg(windows)]
    let slow = "ping -n 6 127.0.0.1 > nul";
    #[cfg(not(windows))]
    let slow = "sleep 5";
    let mut m = shadow(p, &["merge", "t", "--check", slow]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let out = shadow(p, &["diff", "che"]).output().unwrap();
    let _ = m.wait();
    assert!(!String::from_utf8_lossy(&out.stderr).contains("check-"));
}

fn review_task(p: &Path) {
    let run = |args: &[&str]| {
        let o = shadow(p, args).output().unwrap();
        assert!(
            o.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    };
    run(&["new", "t", "--task", "--agent", "boss"]);
    let o = shadow(p, &["path", "t"]).output().unwrap();
    let w = String::from_utf8_lossy(&o.stdout).trim().to_string();
    fs::write(Path::new(&w).join("a.txt"), "changed\n").unwrap();
    run(&["promote", "t", "-m", "m", "--agent", "w1"]);
    run(&["claim", "--agent", "r1", "--role", "reviewer"]);
}

#[test]
fn another_agent_cannot_use_a_review_copy_by_name() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    review_task(p);
    for args in [
        vec![
            "exec",
            "t.review-r1",
            "--agent",
            "r2",
            "--",
            BIN,
            "--version",
        ],
        vec!["drop", "t.review-r1", "--agent", "r2"],
        vec!["merge", "t.review-r1", "--agent", "r2"],
        vec!["sync", "t.review-r1", "--agent", "r2"],
        vec!["diff", "t.review-r1", "--agent", "r2"],
        vec!["path", "t.review-r1", "--agent", "r2"],
    ] {
        assert!(!shadow(p, &args).status().unwrap().success(), "{args:?}");
    }
    // its reviewer and a person with no agent can
    for agent in [&["--agent", "r1"][..], &[]] {
        let mut args = vec!["path", "t.review-r1"];
        args.extend(agent);
        assert!(shadow(p, &args).status().unwrap().success(), "{args:?}");
    }
}

#[test]
fn a_reviewer_whose_copy_is_gone_is_told_so() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    review_task(p);
    assert!(
        shadow(p, &["drop", "t.review-r1"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["exec", "t", "--agent", "r1", "--", BIN, "--version"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("review copy is gone"));
}

#[test]
fn aborting_a_conflicted_revert_drops_its_copy() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "t").join("n.txt"), "n\n").unwrap();
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    fs::write(p.join("n.txt"), "late\n").unwrap();
    let out = shadow(p, &["revert", "t"]).output().unwrap();
    assert!(!out.status.success());
    assert!(
        shadow(p, &["merge", "revert-t", "--abort"])
            .status()
            .unwrap()
            .success()
    );
    let st = shadow(p, &["status"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&st.stdout).contains("revert-t"));
}

#[test]
fn a_task_demoted_while_its_merge_waits_is_not_merged() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    promoted_task(p, "t", "a.txt", "T\n");
    approve_task(p, "t");
    let holder = fs::File::create(p.join(".shadow/merge.lock")).unwrap();
    holder.lock().unwrap();
    let child = shadow(p, &["merge", "t"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert!(
        as_agent(p, "carol", &["demote", "t", "-m", "no"])
            .status
            .success()
    );
    drop(holder);
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("while waiting for another merge"));
    assert_eq!(read(p.join("a.txt")), "a\n");
}

const SEVEN: &str = "1\n2\n3\n4\n5\n6\n7\n";

#[test]
fn reverting_a_sync_keeps_the_project_changes_at_the_next_merge() {
    let proj = project(&[("a.txt", SEVEN), ("w.txt", "w\n")]);
    let p = proj.path();
    let w = new_ws(p, "t");
    fs::write(p.join("a.txt"), "ROOT\n2\n3\n4\n5\n6\n7\n").unwrap();
    assert!(shadow(p, &["sync", "t"]).status().unwrap().success());
    assert!(
        shadow(p, &["revert", "t", "--sync"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(w.join("a.txt")), SEVEN);
    fs::write(w.join("w.txt"), "worker\n").unwrap();
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "ROOT\n2\n3\n4\n5\n6\n7\n");
    assert_eq!(read(p.join("w.txt")), "worker\n");
}

#[test]
fn syncs_and_merges_out_can_be_reverted_after_other_operations() {
    let proj = project(&[("a.txt", SEVEN), ("b.txt", "b\n")]);
    let p = proj.path();
    let s = new_ws(p, "s");
    fs::write(p.join("a.txt"), "R\n2\n3\n4\n5\n6\n7\n").unwrap();
    assert!(shadow(p, &["sync", "s"]).status().unwrap().success());
    fs::write(new_ws(p, "x").join("b.txt"), "X\n").unwrap();
    new_ws(p, "y");
    assert!(
        shadow(p, &["merge", "x", "y", "--out", "o"])
            .status()
            .unwrap()
            .success()
    );
    for later in ["l1", "l2"] {
        new_ws(p, later);
    }
    assert!(
        shadow(p, &["revert", "s", "--sync"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(read(s.join("a.txt")), SEVEN);
    assert!(shadow(p, &["revert", "o"]).status().unwrap().success());
}

#[test]
fn a_conflicting_revert_copy_holds_only_the_touched_files() {
    let proj = project(&[("a.txt", "a\n"), ("keep.txt", "k\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "t").join("n.txt"), "n\n").unwrap();
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    fs::write(p.join("n.txt"), "late\n").unwrap();
    assert!(!shadow(p, &["revert", "t"]).status().unwrap().success());
    let copy = json_out(p, &["path", "revert-t", "--json"], 0);
    let dir = Path::new(copy["path"].as_str().unwrap());
    assert!(!dir.join("keep.txt").exists() && !dir.join("a.txt").exists());
}

#[test]
fn a_slow_revert_check_keeps_its_copy_alive() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    fs::write(new_ws(p, "t").join("a.txt"), "T\n").unwrap();
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    #[cfg(windows)]
    let slow = "ping -n 7 127.0.0.1 > nul";
    #[cfg(not(windows))]
    let slow = "sleep 6";
    let mut child = shadow(p, &["revert", "t", "--check", slow])
        .env("SHADOW_STALE_SECS", "4")
        .spawn()
        .unwrap();
    // Every command cleans up copies whose heartbeat is older than 4 s here.
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert!(
        shadow(p, &["status"])
            .env("SHADOW_STALE_SECS", "4")
            .status()
            .unwrap()
            .success()
    );
    assert!(child.wait().unwrap().success());
    assert_eq!(read(p.join("a.txt")), "a\n");
}

#[test]
fn a_reviewers_diff_shows_what_the_task_changed() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    review_task(p);
    let out = shadow(p, &["diff", "t", "--agent", "r1"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("a.txt"));
}

#[test]
fn a_running_queue_cannot_be_aborted() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for (n, f) in [("q1", "q1.txt"), ("q2", "q2.txt")] {
        promoted_task(p, n, f, "x\n");
        approve_task(p, n);
    }
    #[cfg(windows)]
    let slow = "ping -n 5 127.0.0.1 > nul";
    #[cfg(not(windows))]
    let slow = "sleep 4";
    let mut queue = shadow(p, &["merge", "--approved", "--check", slow])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let out = shadow(p, &["merge", "--approved", "--abort"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("a queue is running now"));
    assert!(queue.wait().unwrap().success());
    assert_eq!(read(p.join("q2.txt")), "x\n");
}

#[test]
fn killed_writes_of_the_event_and_queue_files_are_cleaned_up() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    new_ws(p, "t");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(300);
    let junk: Vec<PathBuf> = ["events.seq.99.0.tmp", "merge-queue.json.99.0.tmp"]
        .iter()
        .map(|n| p.join(".shadow").join(n))
        .collect();
    for j in &junk {
        fs::write(j, "x").unwrap();
        fs::File::options()
            .write(true)
            .open(j)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    assert!(shadow(p, &["status"]).status().unwrap().success());
    assert!(junk.iter().all(|j| !j.exists()));
}

#[test]
fn every_command_flag_and_argument_has_help_text() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let text = |args: &[&str]| {
        let out = shadow(p, args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let top = text(&["--help"]);
    let cmds = top
        .lines()
        .skip_while(|l| !l.starts_with("Commands:"))
        .skip(1)
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .filter(|c| c != "help");
    let mut seen = 0;
    for cmd in cmds {
        seen += 1;
        let help = text(&[cmd.as_str(), "--help"]);
        let lines: Vec<&str> = help.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            // Help may wrap to the next line; none leaves the next line empty or another flag.
            let next = lines.get(i + 1).map_or("", |l| l.trim());
            let t = line.trim();
            let bare = (t.starts_with('-') || t.starts_with('<'))
                && !t.contains("  ")
                && (next.is_empty() || next.starts_with('-') || next.starts_with('<'))
                && !t.starts_with("-h,");
            assert!(!bare, "`{cmd} --help` has no help for: {t}");
        }
    }
    assert!(seen >= 25);
}

fn changed_count(p: &Path) -> i64 {
    json_out(p, &["status", "--json"], 0)[0]["changed_files"]
        .as_i64()
        .unwrap()
}

#[test]
fn status_counts_edited_added_and_deleted_files() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let p = proj.path();
    let ws = new_ws(p, "t");
    assert_eq!(changed_count(p), 0);
    // Same size, so only the modified time or content tells.
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(ws.join("a.txt"), "X\n").unwrap();
    fs::remove_file(ws.join("b.txt")).unwrap();
    fs::write(ws.join("d.txt"), "d\n").unwrap();
    assert_eq!(changed_count(p), 3);
}

#[test]
fn status_works_on_a_baseline_without_modified_times() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let p = proj.path();
    let ws = new_ws(p, "t");
    let file = ws.join(".shadow-baseline.json");
    let raw = read(&file);
    assert!(raw.contains("mtime"));
    let mut json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    for entry in json.as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("mtime");
    }
    fs::write(&file, json.to_string()).unwrap();
    fs::write(ws.join("a.txt"), "X\n").unwrap();
    assert_eq!(changed_count(p), 1);
}

/// Approve and merge task `name`; returns the merge's exit code.
fn merge_task(p: &Path, name: &str) -> Option<i32> {
    approve_task(p, name);
    shadow(p, &["merge", name]).output().unwrap().status.code()
}

#[test]
fn a_person_editing_the_project_keeps_their_edits_when_tasks_merge() {
    let body = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
    let proj = project(&[
        ("mine.txt", "m\n"),
        ("shared.txt", body),
        ("same.txt", body),
    ]);
    let p = proj.path();
    for t in ["t1", "t2", "t3"] {
        json_out(p, &["new", t, "--task", "--json"], 0);
    }
    let ws = |t: &str| PathBuf::from(task_row(p, t)["path"].as_str().unwrap());
    fs::write(ws("t1").join("other.txt"), "t1\n").unwrap();
    fs::write(ws("t2").join("shared.txt"), "TOP\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
    fs::write(ws("t3").join("same.txt"), "1\n2\n3\n4\nTASK\n6\n7\n8\n9\n").unwrap();
    for t in ["t1", "t2", "t3"] {
        assert!(
            as_agent(p, "alice", &["promote", t, "-m", "d"])
                .status
                .success()
        );
    }

    // The person edits while the tasks are in review.
    fs::write(p.join("mine.txt"), "person\n").unwrap();
    fs::write(p.join("shared.txt"), "1\n2\n3\n4\n5\n6\n7\n8\nBOTTOM\n").unwrap();
    fs::write(p.join("same.txt"), "1\n2\n3\n4\nPERSON\n6\n7\n8\n9\n").unwrap();

    assert_eq!(merge_task(p, "t1"), Some(0));
    assert_eq!(read(p.join("mine.txt")), "person\n");
    assert_eq!(read(p.join("other.txt")), "t1\n");
    assert_eq!(merge_task(p, "t2"), Some(0));
    assert_eq!(
        read(p.join("shared.txt")),
        "TOP\n2\n3\n4\n5\n6\n7\n8\nBOTTOM\n"
    );
    assert_eq!(merge_task(p, "t3"), Some(1));
    assert_eq!(read(p.join("same.txt")), "1\n2\n3\n4\nPERSON\n6\n7\n8\n9\n");
}

#[test]
fn a_file_being_written_during_a_merge_is_never_half_written() {
    let proj = project(&[("log.txt", "head\nbody\n"), ("x.txt", "x\n")]);
    let p = proj.path().to_path_buf();
    let made = json_out(&p, &["new", "t", "--task", "--json"], 0);
    let w = PathBuf::from(made["path"].as_str().unwrap());
    fs::write(w.join("log.txt"), "HEAD\nbody\n").unwrap();
    fs::write(w.join("x.txt"), "task\n").unwrap();
    assert!(
        as_agent(&p, "alice", &["promote", "t", "-m", "d"])
            .status
            .success()
    );
    approve_task(&p, "t");

    let path = p.join("log.txt");
    let writer = std::thread::spawn(move || {
        use std::io::Write;
        for i in 0..60 {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "line {i}").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    let code = shadow(&p, &["merge", "t"]).output().unwrap().status.code();
    writer.join().unwrap();

    let log = read(p.join("log.txt"));
    let lines: Vec<&str> = log.lines().collect();
    // Every line the person wrote is there, whole and in order.
    let mine = lines.iter().filter(|l| l.starts_with("line ")).count();
    assert_eq!(mine, 60, "{code:?}: {log}");
    assert!(log.ends_with("line 59\n") && !log.contains("<<<<"));
    assert!(matches!(lines[0], "head" | "HEAD"), "{log}");
    if code == Some(0) {
        assert_eq!(read(p.join("x.txt")), "task\n");
    } else {
        assert_eq!(read(p.join("x.txt")), "x\n");
    }
}

#[cfg(windows)]
#[test]
fn a_file_held_open_for_writing_stops_the_merge_instead_of_losing_writes() {
    let proj = project(&[("log.txt", "head\n")]);
    let p = proj.path();
    let w = new_ws(p, "t");
    fs::write(w.join("log.txt"), "HEAD\n").unwrap();
    let mut held = fs::OpenOptions::new()
        .append(true)
        .open(p.join("log.txt"))
        .unwrap();
    let out = shadow(p, &["merge", "t"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("open for writing"));
    std::io::Write::write_all(&mut held, b"more\n").unwrap();
    drop(held);
    assert_eq!(read(p.join("log.txt")), "head\nmore\n");
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    assert_eq!(read(p.join("log.txt")), "HEAD\nmore\n");
}

#[cfg(windows)]
#[test]
fn undo_refuses_a_file_held_open_for_writing() {
    let proj = project(&[("log.txt", "head\n")]);
    let p = proj.path();
    let w = new_ws(p, "t");
    fs::write(w.join("log.txt"), "HEAD\n").unwrap();
    assert!(shadow(p, &["merge", "t"]).status().unwrap().success());
    let mut held = fs::OpenOptions::new()
        .append(true)
        .open(p.join("log.txt"))
        .unwrap();
    let out = shadow(p, &["undo"]).output().unwrap();
    std::io::Write::write_all(&mut held, b"more\n").unwrap();
    drop(held);
    assert!(
        !out.status.success(),
        "undo replaced an open file; the project now reads {:?}",
        read(p.join("log.txt"))
    );
}

#[cfg(windows)]
#[test]
fn merge_refuses_to_delete_a_file_held_open_for_writing() {
    let proj = project(&[("log.txt", "head\n")]);
    let p = proj.path();
    let w = new_ws(p, "t");
    fs::remove_file(w.join("log.txt")).unwrap();
    let held = fs::OpenOptions::new()
        .append(true)
        .open(p.join("log.txt"))
        .unwrap();
    let out = shadow(p, &["merge", "t"]).output().unwrap();
    drop(held);
    assert!(!out.status.success(), "merge deleted a file being written");
}

#[test]
fn revert_sync_does_not_touch_a_new_workspace_with_an_old_name() {
    let proj = project(&[("a.txt", "old\n")]);
    let p = proj.path();
    new_ws(p, "dev");
    fs::write(p.join("a.txt"), "new\n").unwrap();
    assert!(shadow(p, &["sync", "dev"]).status().unwrap().success());
    assert!(shadow(p, &["drop", "dev"]).status().unwrap().success());
    let fresh = new_ws(p, "dev");
    let out = shadow(p, &["revert", "dev", "--sync"]).output().unwrap();
    assert_eq!(read(fresh.join("a.txt")), "new\n");
    assert!(!out.status.success());
    let ops = json_out(p, &["log", "--ops", "--json"], 0);
    let sync = ops.as_array().unwrap().iter();
    let id = sync.into_iter().find(|o| o["operation"] == "sync").unwrap()["id"].clone();
    let out = shadow(p, &["revert", "--op", id.as_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(read(fresh.join("a.txt")), "new\n");
    assert!(!out.status.success());
}

#[test]
fn revert_sync_refuses_a_task_in_review() {
    let proj = project(&[("a.txt", "old\n")]);
    let p = proj.path();
    assert!(
        shadow(p, &["new", "t", "--task"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["path", "t"]).output().unwrap();
    let w = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    fs::write(p.join("a.txt"), "new\n").unwrap();
    assert!(shadow(p, &["sync", "t"]).status().unwrap().success());
    fs::write(w.join("b.txt"), "work\n").unwrap();
    assert!(
        shadow(p, &["promote", "t", "-m", "done"])
            .status()
            .unwrap()
            .success()
    );
    let out = shadow(p, &["revert", "t", "--sync"]).output().unwrap();
    assert_eq!(read(w.join("a.txt")), "new\n", "changed under review");
    assert!(!out.status.success());
}

#[test]
fn revert_sync_refuses_while_exec_runs_in_the_workspace() {
    let proj = project(&[("a.txt", "old\n")]);
    let p = proj.path();
    let w = new_ws(p, "dev");
    fs::write(p.join("a.txt"), "new\n").unwrap();
    assert!(shadow(p, &["sync", "dev"]).status().unwrap().success());
    let out = shadow(p, &["exec", "dev", "--", BIN, "revert", "dev", "--sync"])
        .output()
        .unwrap();
    assert_eq!(
        read(w.join("a.txt")),
        "new\n",
        "changed under a running exec"
    );
    assert!(!out.status.success());
}

#[cfg(unix)]
#[test]
fn status_counts_a_chmod_only_change() {
    use std::os::unix::fs::PermissionsExt;
    let proj = project(&[("run.sh", "#!/bin/sh\n")]);
    let p = proj.path();
    let w = new_ws(p, "t");
    fs::set_permissions(w.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let rows = json_out(p, &["status", "--json", "--full"], 0);
    assert!(rows.to_string().contains("\"changed_files\":1"), "{rows}");
}

/// Workspaces `a` (first line of zzz.txt) and `b` (its own file), for a merge with `--out`.
fn two_for_out(p: &Path) {
    fs::write(new_ws(p, "a").join("zzz.txt"), "A\n2\n3\n4\n5\n").unwrap();
    fs::write(new_ws(p, "b").join("b.txt"), "b\n").unwrap();
}

#[test]
fn a_merge_out_waits_its_turn_and_keeps_edits_made_meanwhile() {
    let proj = project(&[("zzz.txt", "1\n2\n3\n4\n5\n")]);
    let p = proj.path();
    two_for_out(p);
    let holder = fs::File::create(p.join(".shadow/merge.lock")).unwrap();
    holder.lock().unwrap();
    let mut child = shadow(p, &["merge", "a", "b", "--out", "c"])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let waited = child.try_wait().unwrap().is_none();
    fs::write(p.join("zzz.txt"), "1\n2\n3\n4\nEDIT\n").unwrap();
    drop(holder);
    assert!(child.wait().unwrap().success());
    assert!(waited, "did not wait for the other merge");
    assert!(shadow(p, &["merge", "c"]).status().unwrap().success());
    assert_eq!(read(p.join("zzz.txt")), "A\n2\n3\n4\nEDIT\n");
}

#[test]
fn a_project_edit_during_a_merge_out_is_never_erased() {
    let proj = project(&[("zzz.txt", "1\n2\n3\n4\n5\n")]);
    let p = proj.path();
    // Enough files that the project is still being copied when the edit lands.
    for i in 0..400 {
        put(p, &format!("many/{i}.txt"), &format!("{i}\n"));
    }
    two_for_out(p);
    let mut child = shadow(p, &["merge", "a", "b", "--out", "c"])
        .spawn()
        .unwrap();
    let staged = p.join(".shadow/staging/a+b/zzz.txt");
    while !staged.exists() && child.try_wait().unwrap().is_none() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    fs::write(p.join("zzz.txt"), "1\n2\n3\n4\nEDIT\n").unwrap();
    if child.wait().unwrap().success() {
        assert!(shadow(p, &["merge", "c"]).status().unwrap().success());
        assert_eq!(read(p.join("zzz.txt")), "A\n2\n3\n4\nEDIT\n");
    } else {
        assert_eq!(read(p.join("zzz.txt")), "1\n2\n3\n4\nEDIT\n");
        let rows = json_out(p, &["status", "--json"], 0).to_string();
        assert!(!rows.contains("\"name\":\"c\""), "{rows}");
        let left = fs::read_dir(p.join(".shadow-workspaces")).unwrap();
        let mut names = left.map(|e| e.unwrap().file_name());
        assert!(!names.any(|n| n.to_string_lossy().starts_with("c_")));
    }
}

/// Put a link to the folder `target` at `link`: a junction on Windows.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    junction::create(target, link).unwrap();
}

/// A workspace `dev` with a sync conflict in `d/f.txt`, and a folder outside the project.
fn sync_conflict() -> (tempfile::TempDir, tempfile::TempDir, Workspace) {
    let proj = project(&[]);
    put(proj.path(), "d/f.txt", "base\n");
    let ws = Engine::open(proj.path())
        .unwrap()
        .create("dev", None)
        .unwrap();
    fs::write(file(&ws, "d/f.txt"), "ours\n").unwrap();
    fs::write(proj.path().join("d/f.txt"), "theirs\n").unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("f.txt"), "outside\n").unwrap();
    (proj, outside, ws)
}

#[test]
fn resolve_does_not_write_through_a_linked_folder() {
    let (proj, outside, ws) = sync_conflict();
    let p = proj.path();
    let _ = shadow(p, &["sync", "dev"]).status().unwrap();
    assert!(read(file(&ws, "d/f.txt")).contains("<<<<<<<"));
    fs::remove_dir_all(file(&ws, "d")).unwrap();
    link_folder(outside.path(), &file(&ws, "d"));
    for side in ["workspace", "project"] {
        let args = ["resolve", "dev", "d/f.txt", "--take", side];
        assert!(!shadow(p, &args).status().unwrap().success(), "{side}");
        assert_eq!(read(outside.path().join("f.txt")), "outside\n");
    }
}

#[test]
fn sync_and_commit_do_not_write_through_links_in_shadows_folders() {
    for name in [
        ".shadow-sync-sides",
        ".shadow-baseline",
        ".shadow-checkpoints",
    ] {
        let (proj, outside, ws) = sync_conflict();
        let _ = fs::rename(file(&ws, name), file(&ws, "moved"));
        link_folder(outside.path(), &file(&ws, name));
        for args in [&["sync", "dev"][..], &["commit", "dev", "-m", "x"]] {
            let done = shadow(proj.path(), args).status().unwrap();
            assert!(!done.success(), "{name}: {args:?}");
        }
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1, "{name}");
        assert_eq!(read(file(&ws, "d/f.txt")), "ours\n");
    }
}

#[test]
fn undo_of_a_sync_leaves_a_linked_folder_alone() {
    let (proj, outside, ws) = sync_conflict();
    let p = proj.path();
    fs::remove_dir_all(file(&ws, "d")).unwrap();
    link_folder(outside.path(), &file(&ws, "d"));
    fs::write(p.join("new.txt"), "new\n").unwrap();
    let _ = shadow(p, &["sync", "dev"]).status().unwrap();
    assert_eq!(read(file(&ws, "new.txt")), "new\n");
    fs::write(outside.path().join("f.txt"), "later\n").unwrap();
    assert!(shadow(p, &["undo"]).status().unwrap().success());
    assert!(!file(&ws, "new.txt").exists());
    assert_eq!(read(outside.path().join("f.txt")), "later\n");
}

#[test]
fn undo_of_a_sync_is_refused_whole_when_a_folder_became_a_link() {
    let (proj, _outside, ws) = sync_conflict();
    let p = proj.path();
    fs::write(file(&ws, "d/f.txt"), "base\n").unwrap();
    fs::write(p.join("a.txt"), "new\n").unwrap();
    assert!(shadow(p, &["sync", "dev"]).status().unwrap().success());
    fs::rename(file(&ws, "d"), file(&ws, "real")).unwrap();
    link_folder(&file(&ws, "real"), &file(&ws, "d"));
    assert!(!shadow(p, &["undo"]).status().unwrap().success());
    assert_eq!(read(file(&ws, "a.txt")), "new\n");
}

#[test]
fn a_review_copy_left_behind_by_a_drop_can_be_dropped() {
    let proj = project(&[("a.txt", "a\n")]);
    review_task(proj.path());
    let engine = Engine::open(proj.path())
        .unwrap()
        .acting_as(Some("r1"), false);
    let copy = engine.find("t.review-r1").unwrap();
    let busy = engine.hold(&copy).unwrap();
    engine.drop("t").unwrap();
    drop(busy);
    engine.drop("t.review-r1").unwrap();
}

#[cfg(unix)]
#[test]
fn a_check_does_not_write_through_a_link_in_the_project() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), "keep\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), p.join("config")).unwrap();
    let ws = Engine::open(p).unwrap().create("dev", None).unwrap();
    fs::remove_file(file(&ws, "config")).unwrap();
    fs::write(file(&ws, "config"), "agent\n").unwrap();
    let _ = shadow(p, &["merge", "dev", "--check", "true"]).status();
    assert_eq!(read(outside.path()), "keep\n");
}

#[cfg(unix)]
#[test]
fn a_link_out_of_the_project_can_become_a_real_folder() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let outside = tempfile::tempdir().unwrap();
    link_folder(outside.path(), &p.join("data"));
    let ws = Engine::open(p).unwrap().create("dev", None).unwrap();
    for data in [p.join("data"), file(&ws, "data")] {
        fs::remove_file(data).unwrap();
    }
    put(p, "data/new", "new\n");
    assert!(shadow(p, &["sync", "dev"]).status().unwrap().success());
    assert_eq!(read(file(&ws, "data/new")), "new\n");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn a_project_whose_shadow_folders_are_links_is_refused() {
    for name in [
        ".shadow",
        ".shadow-workspaces",
        ".shadow/creating",
        ".shadow/undo",
        ".shadow/merge.lock",
        ".shadow/undo/op",
        ".shadow/staging/dev",
    ] {
        let proj = project(&[("a.txt", "a\n")]);
        let outside = tempfile::tempdir().unwrap();
        put(outside.path(), "check-1/keep.txt", "keep\n");
        let link = proj.path().join(name);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        link_folder(outside.path(), &link);
        let out = shadow(proj.path(), &["init"]).output().unwrap();
        assert!(!out.status.success(), "{name}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("is a link"), "{name}: {err}");
        assert_eq!(read(outside.path().join("check-1/keep.txt")), "keep\n");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1, "{name}");
    }
}

#[cfg(unix)]
#[test]
fn files_are_not_changed_through_links() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), "keep\n").unwrap();
    let engine = Engine::open(p).unwrap();
    let ws = engine.create("dev", None).unwrap();
    drop(engine);

    let link = |rel: &str| std::os::unix::fs::symlink(outside.path(), p.join(rel)).unwrap();
    link("AGENTS.md");
    assert!(!shadow(p, &["init", "--agents"]).status().unwrap().success());
    fs::create_dir_all(p.join(".shadow/busy")).unwrap();
    link(&format!(".shadow/busy/{}", ws.id));
    let exec = ["exec", "dev", "--", "true"];
    assert!(!shadow(p, &exec).status().unwrap().success());
    link(".shadow/merge.lock");
    assert!(!shadow(p, &["merge", "dev"]).status().unwrap().success());
    assert_eq!(read(outside.path()), "keep\n");
}

#[test]
fn only_the_owner_or_lead_restores_a_checkpoint() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    for (name, lead) in [("led", Some("boss")), ("free", None)] {
        let mut new = vec!["new", name, "--task", "--owner", "alice"];
        new.extend(lead.iter().flat_map(|lead| ["--agent", *lead]));
        assert!(shadow(p, &new).status().unwrap().success());
        let saved = json_out(
            p,
            &["commit", name, "-m", "one", "--agent", "alice", "--json"],
            0,
        );
        let restore = ["restore", saved["id"].as_str().unwrap()];
        assert!(!as_agent(p, "bob", &restore).status.success(), "{name}");
        for agent in lead.into_iter().chain(["alice"]) {
            assert!(as_agent(p, agent, &restore).status.success(), "{agent}");
        }
        assert!(shadow(p, &restore).status().unwrap().success());
    }
}

#[test]
fn a_review_copy_belongs_to_one_task_and_one_reviewer() {
    let proj = project(&[("a.txt", "a\n")]);
    let p = proj.path();
    review_task(p);
    let copy = ["path", "t.review-r1.review-bob"];
    let release = ["release", "t", "-m", "x"];
    assert!(as_agent(p, "r1", &release).status.success());

    // The end of the name is also what bob's copies end with.
    let odd = "r1.review-bob";
    let claim = ["claim", "--role", "reviewer"];
    assert!(as_agent(p, odd, &claim).status.success());
    assert!(as_agent(p, odd, &copy).status.success());
    assert!(!as_agent(p, "bob", &copy).status.success());
    let save = ["commit", copy[1], "-m", "x", "--json"];
    let saved = as_agent(p, odd, &save).stdout;
    let saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    let restore = ["restore", saved["id"].as_str().unwrap()];
    assert!(!as_agent(p, "bob", &restore).status.success());
    assert!(as_agent(p, odd, &release).status.success());

    // A plain workspace that took the name of a dropped copy is not removed with the review.
    assert!(as_agent(p, "r1", &claim).status.success());
    for args in [["drop", "t.review-r1"], ["new", "t.review-r1"]] {
        assert!(shadow(p, &args).status().unwrap().success());
    }
    assert!(as_agent(p, "r1", &release).status.success());
    assert!(workspace_names(p).contains(&"t.review-r1".to_string()));
}
