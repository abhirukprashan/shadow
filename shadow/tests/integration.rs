// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! End-to-end integration tests exercising the public `shadow` API across
//! workspace creation, diffing, conflict detection and atomic merging.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "tests make their own files and read any answer"
)]

use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime};

use shadow::engine::snapshot::{self, Change, ChangeKind};
use shadow::engine::workspace::Engine;
use shadow::merger::conflicts;
use shadow::storage::models::WorkspaceStatus;

/// Create a fresh project root containing `files` (relative path -> contents).
fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (rel, data) in files {
        let path = dir.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }
    dir
}

#[test]
fn init_creates_engine_layout() {
    let proj = project(&[]);
    let _engine = Engine::open(proj.path()).unwrap();
    assert!(proj.path().join(".shadow").is_dir());
    assert!(proj.path().join(".shadow-workspaces").is_dir());
    assert!(proj.path().join(".shadow/staging").is_dir());
}

#[test]
fn cow_creation_seeds_workspace_without_touching_root() {
    let proj = project(&[("src/main.rs", "fn main() {}"), ("README.md", "hi")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("feature", None).unwrap();

    // Workspace contains a real physical copy of the base files.
    assert!(Path::new(&ws.path).join("src/main.rs").exists());
    assert!(Path::new(&ws.path).join("README.md").exists());

    // No engine internals leaked into the workspace.
    assert!(!Path::new(&ws.path).join(".shadow").exists());

    // Mutating the workspace leaves the root untouched (CoW isolation).
    fs::write(Path::new(&ws.path).join("README.md"), "changed in ws").unwrap();
    assert_eq!(
        fs::read_to_string(proj.path().join("README.md")).unwrap(),
        "hi"
    );
}

#[test]
fn stacked_workspace_tracks_parent_lineage() {
    let proj = project(&[("a.txt", "a")]);
    let engine = Engine::open(proj.path()).unwrap();
    let parent = engine.create("base", None).unwrap();
    let child = engine.create("stacked", Some("base")).unwrap();
    assert_eq!(child.parent_id, Some(parent.id));
    assert!(Path::new(&child.path).join("a.txt").exists());
}

#[test]
fn diff_reports_changes_against_baseline() {
    let proj = project(&[("keep.txt", "k"), ("mod.txt", "old"), ("gone.txt", "x")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let ws_path = Path::new(&ws.path).to_path_buf();

    fs::write(ws_path.join("mod.txt"), "new").unwrap();
    fs::remove_file(ws_path.join("gone.txt")).unwrap();
    fs::write(ws_path.join("added.txt"), "brand new").unwrap();

    let base = engine.baseline(&ws).unwrap();
    let changes = snapshot::diff(&base, &engine.workspace_manifest(&ws).unwrap());
    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    assert!(paths.contains(&"mod.txt"));
    assert!(paths.contains(&"gone.txt"));
    assert!(paths.contains(&"added.txt"));
    assert!(!paths.contains(&"keep.txt"));
}

#[test]
fn merge_applies_changes_atomically_to_root() {
    let proj = project(&[("src/lib.rs", "old")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("src/lib.rs"), "new").unwrap();
    fs::write(Path::new(&ws.path).join("extra.txt"), "extra").unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert!(report.clean);
    assert_eq!(
        fs::read_to_string(proj.path().join("src/lib.rs")).unwrap(),
        "new"
    );
    assert_eq!(
        fs::read_to_string(proj.path().join("extra.txt")).unwrap(),
        "extra"
    );
    // Workspace is consumed: no longer resolvable, and its directory is gone,
    // but the metadata record survives flagged `Merged` as project history.
    assert!(engine.find("dev").is_err());
    assert!(!Path::new(&ws.path).exists());
    let all = engine.list().unwrap();
    assert!(
        all.iter()
            .any(|w| w.name == "dev" && w.status == WorkspaceStatus::Merged)
    );
}

#[test]
fn reconcile_keeps_merged_records() {
    let proj = project(&[("a.txt", "a")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("a.txt"), "merged").unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);

    // A merged record has no directory by design; reconciliation must not
    // mistake it for a ghost and prune it.
    let pruned = engine.reconcile().unwrap();
    assert_eq!(pruned, 0);
    let all = engine.list().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].status, WorkspaceStatus::Merged);
}

#[test]
fn merge_aborts_on_conflict_and_preserves_root() {
    let proj = project(&[("f.txt", "base")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();

    // Both sides change the same file differently.
    fs::write(Path::new(&ws.path).join("f.txt"), "workspace").unwrap();
    fs::write(proj.path().join("f.txt"), "root").unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert!(!report.conflicts.is_empty());
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, "f.txt");
    // A machine-readable manifest is emitted for agents/IDEs.
    let json = report.conflicts_json.as_ref().expect("conflicts.json path");
    assert!(json.exists());

    // Root preserved, workspace preserved so the user can resolve.
    assert_eq!(
        fs::read_to_string(proj.path().join("f.txt")).unwrap(),
        "root"
    );
    assert!(engine.find("dev").is_ok());
}

#[test]
fn promotion_auto_merges_non_overlapping_edits() {
    let base = "one\ntwo\nthree\nfour\nfive\n";
    let proj = project(&[("f.txt", base)]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let ws_path = Path::new(&ws.path).to_path_buf();

    // Workspace edits the first line; root edits the last line.
    fs::write(ws_path.join("f.txt"), "ONE\ntwo\nthree\nfour\nfive\n").unwrap();
    fs::write(proj.path().join("f.txt"), "one\ntwo\nthree\nfour\nFIVE\n").unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert!(report.clean, "non-overlapping hunks should auto-merge");
    let merged = fs::read_to_string(proj.path().join("f.txt")).unwrap();
    assert!(merged.contains("ONE"));
    assert!(merged.contains("FIVE"));
    // No conflict markers leaked into the merged file.
    assert!(!merged.contains("<<<<<<<"));
}

#[test]
fn promotion_writes_git_conflict_markers_on_overlap() {
    let base = "one\ntwo\nthree\n";
    let proj = project(&[("f.txt", base)]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let ws_path = Path::new(&ws.path).to_path_buf();

    fs::write(ws_path.join("f.txt"), "one\nOURS\nthree\n").unwrap();
    fs::write(proj.path().join("f.txt"), "one\nTHEIRS\nthree\n").unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert!(!report.conflicts.is_empty());
    let staged = fs::read_to_string(&report.conflicts[0].staged_path).unwrap();
    assert!(staged.contains("<<<<<<<"));
    assert!(staged.contains("======="));
    assert!(staged.contains(">>>>>>>"));
    // Root remains pristine (no markers written there).
    assert_eq!(
        fs::read_to_string(proj.path().join("f.txt")).unwrap(),
        "one\nTHEIRS\nthree\n"
    );
}

#[test]
fn integration_merges_two_workspaces_into_new_one() {
    let proj = project(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    let beta = engine.create("beta", None).unwrap();

    fs::write(Path::new(&alpha.path).join("a.txt"), "a-alpha\n").unwrap();
    fs::write(Path::new(&beta.path).join("b.txt"), "b-beta\n").unwrap();

    let report = conflicts::integrate(&engine, "alpha", "beta", "combined", false).unwrap();
    assert!(report.clean);
    assert_eq!(report.output_workspace.as_deref(), Some("combined"));

    let combined = engine.find("combined").unwrap();
    assert_eq!(
        fs::read_to_string(Path::new(&combined.path).join("a.txt")).unwrap(),
        "a-alpha\n"
    );
    assert_eq!(
        fs::read_to_string(Path::new(&combined.path).join("b.txt")).unwrap(),
        "b-beta\n"
    );

    // Sources are untouched and remain discoverable.
    assert!(engine.find("alpha").is_ok());
    assert!(engine.find("beta").is_ok());
    assert_eq!(
        fs::read_to_string(proj.path().join("a.txt")).unwrap(),
        "a\n"
    );
}

#[test]
fn reconcile_prunes_ghost_metadata() {
    let proj = project(&[("a.txt", "a")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("ghost", None).unwrap();

    // Simulate a user running `rm -rf` on the workspace directory.
    fs::remove_dir_all(&ws.path).unwrap();

    let pruned = engine.reconcile().unwrap();
    assert_eq!(pruned, 1);
    assert!(engine.find("ghost").is_err());
}

#[test]
fn dropping_parent_detaches_children_without_data_loss() {
    let proj = project(&[("shared.txt", "data")]);
    let engine = Engine::open(proj.path()).unwrap();
    let parent = engine.create("parent", None).unwrap();
    let child = engine.create("child", Some("parent")).unwrap();
    let child_path = Path::new(&child.path).to_path_buf();

    engine.drop("parent").unwrap();

    // Child survives with its data and is detached from the dropped parent.
    assert!(child_path.join("shared.txt").exists());
    let still = engine.find("child").unwrap();
    assert_eq!(still.parent_id, None);
    let _ = parent;
}

#[test]
fn heartbeat_marks_abandoned_workspace() {
    let proj = project(&[("a.txt", "a")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("live", None).unwrap();
    assert!(engine.is_alive(&ws));

    // Remove the lock file to simulate an expired/absent heartbeat.
    fs::remove_file(Path::new(&ws.path).join(".shadow-lock")).unwrap();
    assert!(!engine.is_alive(&ws));
}

#[test]
fn promotion_rejects_traversing_manifest_keys() {
    let proj = project(&[("a.txt", "a")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("a.txt"), "changed").unwrap();

    // Pretend the workspace came from someone else. The baseline manifest is
    // a plain file, so an attacker can slip `../PWNED.txt` into it.
    let manifest_path = Path::new(&ws.path).join(".shadow-baseline.json");
    let mut v: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    v["../PWNED.txt"] = serde_json::json!({ "size": 0, "hash": "0".repeat(64) });
    fs::write(&manifest_path, serde_json::to_vec(&v).unwrap()).unwrap();

    let err = conflicts::promote(&engine, "dev", false).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("unsafe path"), "unexpected error: {text}");
    assert!(!proj.path().join("../PWNED.txt").exists());
    assert!(!proj.path().join("PWNED.txt").exists());
}

#[test]
fn name_traversal_is_rejected() {
    let proj = project(&[("a.txt", "a")]);
    let engine = Engine::open(proj.path()).unwrap();
    assert!(engine.create("../../tmp/evil", None).is_err());
    assert!(engine.create("a/b", None).is_err());
    assert!(engine.find("../x").is_err());
    let escapes = proj
        .path()
        .join(".shadow-workspaces")
        .read_dir()
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(escapes, 0);
}

#[test]
fn promotion_never_follows_workspace_symlinks() {
    let proj = project(&[("a.txt", "a")]);
    // A file outside the project that a malicious workspace will try to leak.
    let secret_dir = tempfile::tempdir().unwrap();
    let secret = secret_dir.path().join("secret.txt");
    fs::write(&secret, "TOP SECRET").unwrap();

    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("a.txt"), "changed").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, Path::new(&ws.path).join("leak.txt")).unwrap();

    // The manifest walk skips symlinks, so add an entry by hand to force
    // `leak.txt` into the merge decisions.
    let manifest_path = Path::new(&ws.path).join(".shadow-baseline.json");
    let mut v: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    v["leak.txt"] = serde_json::json!({ "size": 10, "hash": "x".repeat(64) });
    fs::write(&manifest_path, serde_json::to_vec(&v).unwrap()).unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert!(report.clean);
    let leak = proj.path().join("leak.txt");
    assert!(!leak.exists(), "symlink content was exfiltrated!");
    if leak.exists() {
        assert_ne!(fs::read_to_string(&leak).unwrap(), "TOP SECRET");
    }
}

fn listed(changes: Vec<Change>) -> Vec<(String, ChangeKind)> {
    changes.into_iter().map(|c| (c.path, c.kind)).collect()
}

#[test]
fn workspace_changes_match_the_engine_without_a_database() {
    let proj = project(&[("keep.txt", "k"), ("mod.txt", "old"), ("gone.txt", "bye")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let dir = Path::new(&ws.path);
    fs::write(dir.join("mod.txt"), "new").unwrap();
    fs::remove_file(dir.join("gone.txt")).unwrap();
    fs::write(dir.join("added.txt"), "hi").unwrap();

    let expected = snapshot::diff(
        &engine.baseline(&ws).unwrap(),
        &engine.workspace_manifest(&ws).unwrap(),
    );
    drop(engine);
    let actual = snapshot::workspace_changes(dir).unwrap();
    assert_eq!(listed(actual), listed(expected));
}

#[test]
fn a_file_only_the_workspace_changed_is_copied_with_a_fresh_time() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let edited = Path::new(&ws.path).join("f.txt");
    fs::write(&edited, "ws\n").unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(978_307_200);
    fs::File::options()
        .write(true)
        .open(&edited)
        .unwrap()
        .set_modified(old)
        .unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    let root = proj.path().join("f.txt");
    assert_eq!(fs::read_to_string(&root).unwrap(), "ws\n");
    let modified = fs::metadata(&root).unwrap().modified().unwrap();
    assert!(SystemTime::now().duration_since(modified).unwrap() < Duration::from_secs(600));
}

#[cfg(unix)]
#[test]
fn a_file_only_the_workspace_changed_keeps_its_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let proj = project(&[("secret", "s\n")]);
    fs::set_permissions(
        proj.path().join("secret"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("secret"), "changed\n").unwrap();
    let script = Path::new(&ws.path).join("new.sh");
    fs::write(&script, "echo\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    let mode = |rel: &str| {
        fs::metadata(proj.path().join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("secret"), 0o600);
    assert_eq!(mode("new.sh"), 0o755);
}

#[test]
fn integration_refuses_while_a_source_is_in_use() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    engine.create("beta", None).unwrap();
    let _busy = engine.hold(&alpha).unwrap();

    assert!(conflicts::integrate(&engine, "alpha", "beta", "out", false).is_err());
    assert!(engine.find("out").is_err());
}

#[test]
fn a_failing_create_step_leaves_no_workspace_behind() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let res = engine.create_with("half", None, &Default::default(), |_| anyhow::bail!("boom"));
    assert!(res.is_err());
    assert!(engine.find("half").is_err());
    assert!(
        !proj
            .path()
            .join(".shadow/creating")
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
    let left = proj.path().join(".shadow-workspaces").read_dir().unwrap();
    assert!(left.flatten().all(|e| e.file_name() == ".gitignore"));
}

#[test]
fn both_sides_adding_a_text_file_get_conflict_markers() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    let beta = engine.create("beta", None).unwrap();
    fs::write(Path::new(&alpha.path).join("new.txt"), "from alpha\n").unwrap();
    fs::write(Path::new(&beta.path).join("new.txt"), "from beta\n").unwrap();

    let report = conflicts::integrate(&engine, "alpha", "beta", "out", false).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    let text = fs::read_to_string(&report.conflicts[0].staged_path).unwrap();
    assert!(
        text.contains("<<<<<<< alpha") && text.contains(">>>>>>> beta"),
        "{text}"
    );
}

#[test]
fn a_file_and_a_folder_with_one_name_are_a_clean_conflict() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    let beta = engine.create("beta", None).unwrap();
    fs::write(Path::new(&alpha.path).join("x"), "file\n").unwrap();
    fs::create_dir_all(Path::new(&beta.path).join("x")).unwrap();
    fs::write(Path::new(&beta.path).join("x/y"), "inside\n").unwrap();

    let report = conflicts::integrate(&engine, "alpha", "beta", "out", false).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, "x");
    assert!(engine.find("out").is_err());
    assert!(!proj.path().join("x").exists());
}

#[test]
fn stale_saved_resolutions_are_pruned_after_a_merge() {
    let proj = project(&[("a.txt", "a\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    engine.create("dev", None).unwrap();
    let saved = proj.path().join(".shadow/resolved").join("0".repeat(64));
    fs::create_dir_all(&saved).unwrap();
    let file = saved.join("a.txt");
    fs::write(&file, "old edit").unwrap();
    let past = SystemTime::now() - Duration::from_secs(40 * 24 * 3600);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(past)
        .unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert!(!saved.exists());
}

#[test]
fn an_lf_edit_of_a_crlf_project_file_keeps_crlf() {
    let proj = project(&[("doc.txt", "one\r\ntwo\r\nthree\r\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(
        Path::new(&ws.path).join("doc.txt"),
        "one\ntwo changed\nthree\n",
    )
    .unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(
        fs::read_to_string(proj.path().join("doc.txt")).unwrap(),
        "one\r\ntwo changed\r\nthree\r\n"
    );
}

#[test]
fn integration_combines_two_edits_of_a_file_the_root_did_not_change() {
    let text = "1\n2\n3\n4\n5\n6\n7\n8\n";
    let proj = project(&[("f.txt", text)]);
    let engine = Engine::open(proj.path()).unwrap();
    let alpha = engine.create("alpha", None).unwrap();
    let beta = engine.create("beta", None).unwrap();
    fs::write(
        Path::new(&alpha.path).join("f.txt"),
        "A\n2\n3\n4\n5\n6\n7\n8\n",
    )
    .unwrap();
    fs::write(
        Path::new(&beta.path).join("f.txt"),
        "1\n2\n3\n4\n5\n6\n7\nB\n",
    )
    .unwrap();

    assert!(
        conflicts::integrate(&engine, "alpha", "beta", "out", false)
            .unwrap()
            .clean
    );
    let out = engine.find("out").unwrap();
    assert_eq!(
        fs::read_to_string(Path::new(&out.path).join("f.txt")).unwrap(),
        "A\n2\n3\n4\n5\n6\n7\nB\n"
    );
}

#[test]
fn marker_text_already_in_the_file_does_not_block_resolving() {
    let base = "<<<<<<< HEAD\nx\n>>>>>>> x\nmid\nend\n";
    let proj = project(&[("f.txt", base)]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(
        Path::new(&ws.path).join("f.txt"),
        base.replace("mid", "ws-mid"),
    )
    .unwrap();
    fs::write(proj.path().join("f.txt"), base.replace("mid", "root-mid")).unwrap();

    let report = conflicts::promote(&engine, "dev", false).unwrap();
    assert_eq!(report.conflicts.len(), 1);
    let staged = report.conflicts[0].staged_path.clone();

    // Half done: our own marker line is still there.
    fs::write(&staged, "<<<<<<< dev\nstill here\n").unwrap();
    assert_eq!(
        conflicts::promote(&engine, "dev", false)
            .unwrap()
            .conflicts
            .len(),
        1
    );

    let resolved = "<<<<<<< HEAD\nx\n>>>>>>> x\nresolved\nend\n";
    fs::write(&staged, resolved).unwrap();
    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert_eq!(
        fs::read_to_string(proj.path().join("f.txt")).unwrap(),
        resolved
    );
}

#[test]
fn diff_piped_into_a_closed_reader_exits_quietly() {
    let base: String = (0..100_000).map(|i| format!("line {i}\n")).collect();
    let changed: String = (0..100_000).map(|i| format!("changed {i}\n")).collect();
    let proj = project(&[("big.txt", base.as_str())]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("big.txt"), changed).unwrap();
    drop(engine);

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_shadow"))
        .current_dir(proj.path())
        .args(["diff", "dev"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut head = [0u8; 16];
    out.read_exact(&mut head).unwrap();
    drop(out);
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[cfg(unix)]
#[test]
fn a_link_replaced_by_a_file_does_not_become_writable_for_everyone() {
    use std::os::unix::fs::PermissionsExt;
    let proj = project(&[("target", "t\n")]);
    std::os::unix::fs::symlink("target", proj.path().join("link")).unwrap();
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let link = Path::new(&ws.path).join("link");
    fs::remove_file(&link).unwrap();
    fs::write(&link, "now a file\n").unwrap();
    fs::set_permissions(&link, fs::Permissions::from_mode(0o644)).unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    let md = fs::symlink_metadata(proj.path().join("link")).unwrap();
    assert!(md.is_file());
    assert_eq!(md.permissions().mode() & 0o777, 0o644);
}

#[test]
fn a_conflict_is_reported_even_when_nobody_reads_the_output() {
    let proj = project(&[("f.txt", "base\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    fs::write(Path::new(&ws.path).join("f.txt"), "ours\n").unwrap();
    fs::write(proj.path().join("f.txt"), "theirs\n").unwrap();
    drop(engine);

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_shadow"))
        .current_dir(proj.path())
        .args(["merge", "dev"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

#[cfg(unix)]
#[test]
fn a_merged_link_does_not_touch_what_it_points_to() {
    let proj = project(&[("target.txt", "t\n")]);
    let engine = Engine::open(proj.path()).unwrap();
    let ws = engine.create("dev", None).unwrap();
    let old = std::time::UNIX_EPOCH + Duration::from_secs(978_307_200);
    let target = proj.path().join("target.txt");
    fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(old)
        .unwrap();
    // A dangling link, and one to a project file.
    std::os::unix::fs::symlink("missing.txt", Path::new(&ws.path).join("dangling")).unwrap();
    std::os::unix::fs::symlink("target.txt", Path::new(&ws.path).join("link")).unwrap();

    assert!(conflicts::promote(&engine, "dev", false).unwrap().clean);
    assert!(
        fs::symlink_metadata(proj.path().join("dangling"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), old);
}
