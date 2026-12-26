// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;

#[test]
fn short_names_of_reserved_names_are_recognised() {
    use crate::co_w::cow::short_alias;
    for name in [
        "SHADOW~1",
        "shadow~2",
        "SHADOW~1.JSO",
        "SH1A2B~1",
        "SHADO~12",
    ] {
        assert!(short_alias(name, ".shadow-workspaces"), "{name}");
    }
    assert!(short_alias("GIT~2", ".git") && short_alias("GI0F3A~1", ".git"));
    for name in [
        "a~1.txt",
        "SHADOWS~1",
        "SHADOW~",
        "SHADOW~1x",
        "SHADOW",
        "shadow~draft",
    ] {
        assert!(!short_alias(name, ".shadow-workspaces"), "{name}");
    }
    // Cut inside the `é`, this name once crashed every walk.
    assert!(!short_alias("aéabc~1", ".git"));
    assert!(!short_alias("a~1.txt", ".git") && !short_alias("SHADOW~1", ".git"));
}

#[test]
#[cfg(windows)]
fn other_windows_spellings_of_reserved_names_are_refused() {
    for rel in [
        ".GIT/config",
        ".Shadow/x",
        ".git./config",
        ".git /config",
        "GIT~1/config",
        ".git::$INDEX_ALLOCATION/config",
        "C:x",
    ] {
        assert!(sanitize_rel(rel).is_err(), "{rel}");
    }
    assert!(sanitize_rel("src/a~1.txt").is_ok());
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

fn apply(dir: &Path, root: &Path, writes: &[String], deletes: &[String]) -> Result<()> {
    let staged = Staged {
        dir: dir.to_path_buf(),
        writes: writes.to_vec(),
        deletes: deletes.to_vec(),
    };
    staged.apply(root)
}

#[test]
fn apply_swaps_files_and_directories() {
    let dir = tempfile::tempdir().unwrap();
    let (staging, root) = (dir.path().join("staging"), dir.path().join("root"));
    fs::create_dir_all(staging.join("b")).unwrap();
    fs::create_dir_all(root.join("a/deep")).unwrap();
    fs::write(root.join("a/deep/old"), b"old").unwrap();
    fs::write(root.join("b"), b"old").unwrap();
    fs::write(staging.join("a"), b"new").unwrap();
    fs::write(staging.join("b/x"), b"new").unwrap();

    let writes = strings(&["a", "b/x"]);
    // A file the merge does not know about blocks it before any change.
    fs::write(root.join("a/extra"), b"keep").unwrap();
    assert!(apply(&staging, &root, &writes, &strings(&["a/deep/old", "b"])).is_err());
    assert!(root.join("a/deep/old").exists() && root.join("b").is_file());

    fs::remove_file(root.join("a/extra")).unwrap();
    apply(&staging, &root, &writes, &strings(&["a/deep/old", "b"])).unwrap();
    assert_eq!(fs::read(root.join("a")).unwrap(), b"new");
    assert_eq!(fs::read(root.join("b/x")).unwrap(), b"new");
}

#[cfg(unix)]
#[test]
fn apply_never_goes_through_a_symlinked_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (staging, root) = (dir.path().join("staging"), dir.path().join("root"));
    let outside = dir.path().join("outside");
    for d in [&staging.join("d"), &root, &outside] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(outside.join("x"), b"precious").unwrap();
    fs::write(staging.join("d/x"), b"new").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("d")).unwrap();

    assert!(apply(&staging, &root, &strings(&["d/x"]), &[]).is_err());
    apply(&staging, &root, &[], &strings(&["d/x"])).unwrap();
    assert_eq!(fs::read(outside.join("x")).unwrap(), b"precious");
}

#[test]
fn sanitize_rel_accepts_clean_paths() {
    assert!(sanitize_rel("a.txt").is_ok());
    assert!(sanitize_rel("nested/deep/file.rs").is_ok());
    assert!(sanitize_rel("weird name +1.md").is_ok());
}

#[test]
fn sanitize_rel_rejects_traversal_and_reserved() {
    assert!(sanitize_rel("../escape.txt").is_err());
    assert!(sanitize_rel("a/../../escape.txt").is_err());
    assert!(sanitize_rel("/absolute.txt").is_err());
    assert!(sanitize_rel(".").is_err());
    assert!(sanitize_rel("..").is_err());
    assert!(sanitize_rel("").is_err());
    assert!(sanitize_rel(".shadow/evil").is_err());
    assert!(sanitize_rel(".shadow-lock").is_err());
    assert!(sanitize_rel("a/.shadow/x").is_err());
}
