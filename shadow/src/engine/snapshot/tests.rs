// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;
use std::fs;

fn write(dir: &Path, name: &str, data: &[u8]) {
    let p = dir.join(name);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, data).unwrap();
}

#[test]
fn detects_added_modified_deleted() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "keep.txt", b"same");
    write(dir.path(), "mod.txt", b"old");
    write(dir.path(), "gone.txt", b"bye");
    let base = compute(dir.path()).unwrap();

    fs::write(dir.path().join("mod.txt"), b"new").unwrap();
    fs::remove_file(dir.path().join("gone.txt")).unwrap();
    write(dir.path(), "added.txt", b"hi");
    let other = compute(dir.path()).unwrap();

    let changes = diff(&base, &other);
    let kinds: Vec<_> = changes.iter().map(|c| (c.kind, c.path.as_str())).collect();
    assert!(kinds.contains(&(ChangeKind::Added, "added.txt")));
    assert!(kinds.contains(&(ChangeKind::Modified, "mod.txt")));
    assert!(kinds.contains(&(ChangeKind::Deleted, "gone.txt")));
    assert!(!kinds.iter().any(|(_, p)| *p == "keep.txt"));

    assert_eq!(changes.len(), 3);
    assert!(diff(&base, &base).is_empty());
}

#[test]
fn only_links_inside_the_project_are_tracked() {
    let root = Path::new("no-such-root");
    let ok = |rel: &str, to: &str| link_stays_inside(root, Path::new(rel), Path::new(to));
    assert!(ok("link", "file"));
    assert!(ok("a/link", "../b/file"));
    assert!(ok("a/b/link", "./../../file"));
    assert!(ok("a/b/link", "dir/../file"));
    assert!(!ok("link", "/etc/passwd"));
    assert!(!ok("link", "../file"));
    assert!(!ok("a/link", "../../file"));
    assert!(!ok("link", "dir/../../file"));
}

#[cfg(unix)]
#[test]
fn links_are_checked_through_the_folders_on_the_way() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("x"), b"x").unwrap();
    let ok = |rel: &str, to: &str| link_stays_inside(root, Path::new(rel), Path::new(to));
    assert!(ok("l", "x"));
    assert!(ok("l", "sub/x"));
    assert!(ok("l", "sub/../x"));
    assert!(!ok("l", "../x"));
    assert!(!ok("l", "sub/../../x"));
    // A folder on the way that is a link is refused, but only when it is not the last part.
    std::os::unix::fs::symlink(dir.path().join("sub"), root.join("a")).unwrap();
    assert!(!ok("l", "a/x"));
    assert!(!ok("l", "a/../x"));
    assert!(!ok("l", "a"));
    assert!(!ok("l", "a/"));
    std::os::unix::fs::symlink("sub", root.join("b")).unwrap();
    assert!(ok("l", "b"));
    assert!(!ok("l", "b/"));
    assert!(!ok("l", "b/."));
    std::os::unix::fs::symlink("b", root.join("c")).unwrap();
    assert!(ok("l", "c"));
    std::os::unix::fs::symlink("e", root.join("d")).unwrap();
    std::os::unix::fs::symlink("d", root.join("e")).unwrap();
    assert!(!ok("l", "d"));
}

#[test]
fn hashes_large_file_with_constant_memory() {
    let dir = tempfile::tempdir().unwrap();
    // 5 MiB of non-trivial content exercises the chunked read loop.
    let chunk: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let mut big = Vec::with_capacity(5 * 1024 * 1024);
    while big.len() < 5 * 1024 * 1024 {
        big.extend_from_slice(&chunk);
    }
    fs::write(dir.path().join("big.bin"), &big).unwrap();

    let m = compute(dir.path()).unwrap();
    assert_eq!(m["big.bin"].size, big.len() as u64);
    assert_eq!(m["big.bin"].hash.len(), 64);
}

#[cfg(unix)]
#[test]
fn non_utf8_names_round_trip_and_reserved_chars_are_refused() {
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    let raw = PathBuf::from(std::ffi::OsStr::from_bytes(b"dir/caf\xe9\xff.txt"));
    let key = rel_name(&raw).unwrap();
    assert_eq!(rel_path(&key), raw);
    assert_eq!(rel_name(Path::new("plain/a.txt")).unwrap(), "plain/a.txt");
    assert_eq!(rel_path("plain/a.txt"), Path::new("plain/a.txt"));
    assert!(rel_name(Path::new("x\u{10FF41}y")).is_err());
}
