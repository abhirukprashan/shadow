// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;

#[test]
fn detects_a_name() {
    let name = detect_fs_name(Path::new("."));
    assert!(!name.is_empty());
    assert!(!cfg!(windows) || name != "unknown");
}

#[test]
#[cfg(windows)]
fn canonical_paths_are_plain() {
    let dir = tempfile::tempdir().unwrap();
    let path = canonicalize(dir.path()).unwrap();
    assert!(!path.to_str().unwrap().starts_with(r"\\"), "{path:?}");
    assert!(path.is_dir());
}
