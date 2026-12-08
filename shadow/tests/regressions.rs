// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! Parallel CLI use, integration merges against a moving root, resolving
//! conflicts through the staged files, checkpoints, undo, and what is tracked.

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
    assert!(conflicts::promote(&engine, "dev").unwrap().clean);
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
    let _ = fs::remove_file(file(&ws, "node_modules/p"));
    put(Path::new(&ws.path), "node_modules/p/i.js", "ws\n");
    fs::write(file(&ws, "f.txt"), "ws\n").unwrap();
    let report = conflicts::promote(&engine, "dev").unwrap();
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

        let report = conflicts::promote(&engine, "dev").unwrap();
        assert!(report.clean, "{marked}");
        assert_eq!(report.written, ["f.txt"], "{marked}");
        assert!(report.deleted.is_empty(), "{marked}");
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

    engine.restore(&one.id.to_string()[..8]).unwrap();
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
    assert!(conflicts::promote(&engine, "dev").unwrap().clean);
    assert!(!proj.path().join(".shadow-checkpoints").exists());
    assert!(engine.restore(&one.id.to_string()).is_err());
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

    // Undoing `new` drops the workspace, work included; undo again returns it.
    let fresh = engine.create("fresh", None).unwrap();
    fs::write(file(&fresh, "f.txt"), "work\n").unwrap();
    engine.undo().unwrap();
    assert!(engine.find("fresh").is_err());
    engine.undo().unwrap();
    assert_eq!(
        read(file(&engine.find("fresh").unwrap(), "f.txt")),
        "work\n"
    );
}

#[test]
fn undo_merge_restores_the_root_and_the_workspace() {
    let proj = project(&[("f.txt", "base\n"), ("gone.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(file(&ws, "f.txt"), "ws\n").unwrap();
    fs::write(file(&ws, "new.txt"), "ws\n").unwrap();
    fs::remove_file(file(&ws, "gone.txt")).unwrap();
    assert!(conflicts::promote(&engine, "dev").unwrap().clean);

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
    assert!(conflicts::promote(&engine, "dev").unwrap().clean);
    assert_eq!(read(proj.path().join("f.txt")), "ws\n");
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

        assert!(conflicts::promote(&engine, "dev").unwrap().clean);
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
        assert!(conflicts::promote(&engine, "dev").unwrap().clean);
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
        let report = conflicts::promote(&engine, "dev").unwrap();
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
        assert!(conflicts::promote(&engine, "dev").unwrap().clean);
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
        assert!(conflicts::promote(&engine, "dev").unwrap().clean);
        assert_eq!(mode(proj.path().join("run.sh")), 0o755);
        assert_eq!(read(proj.path().join("f.txt")), "y\n");
    }
}
