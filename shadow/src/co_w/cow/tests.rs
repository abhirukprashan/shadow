// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;

#[test]
fn materialize_copies_tree_and_agrees_with_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("deep")).unwrap();
    std::fs::create_dir_all(src.join(".shadow")).unwrap();
    std::fs::write(src.join("root.txt"), b"root").unwrap();
    std::fs::write(src.join("deep/leaf.txt"), b"leaf").unwrap();
    std::fs::write(src.join(".shadow/db"), b"secret").unwrap();
    let ro = src.join("ro.txt");
    std::fs::write(&ro, b"ro").unwrap();
    let mut perm = std::fs::metadata(&ro).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&ro, perm).unwrap();

    let (base, ws) = (dir.path().join("base"), dir.path().join("ws"));
    let mut manifest = materialize(&src, &base, &ws).unwrap();
    manifest.values_mut().for_each(|e| e.mtime = None);
    assert_eq!(manifest.len(), 3);
    assert_eq!(manifest, snapshot::compute(&base).unwrap());
    assert_eq!(manifest, snapshot::compute(&ws).unwrap());
    assert!(!ws.join(".shadow").exists());
    for dir in [&base, &ws] {
        assert!(
            std::fs::metadata(dir.join("ro.txt"))
                .unwrap()
                .permissions()
                .readonly()
        );
    }
}

#[test]
fn tree_stats_matches_copy_set_and_sums_sizes() {
    let base = tempfile::tempdir().unwrap();
    let src = base.path().join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::create_dir_all(src.join("target")).unwrap();
    std::fs::create_dir_all(src.join(".git")).unwrap();
    std::fs::write(src.join("a.txt"), b"12345").unwrap();
    std::fs::write(src.join("sub/b.txt"), b"abc").unwrap();
    std::fs::write(src.join("target/CACHEDIR.TAG"), b"").unwrap();
    std::fs::write(src.join("target/big.o"), b"should be ignored").unwrap();
    std::fs::write(src.join(".git/config"), b"ignored").unwrap();

    let (bytes, files) = tree_stats(&src).unwrap();
    assert_eq!(files, 2);
    assert_eq!(bytes, 8);
}

#[test]
fn rules_match_names_paths_and_folders() {
    let rules: Vec<String> = ["data/", "*.log", "sub/keep.txt", "/top.txt"]
        .map(String::from)
        .to_vec();
    assert!(ignored(&rules, "data", true));
    assert!(ignored(&rules, "data/x.txt", false));
    assert!(!ignored(&rules, "data", false));
    assert!(!ignored(&rules, "datafile", false));
    assert!(ignored(&rules, "x.log", false));
    assert!(ignored(&rules, "a/b.log", false));
    assert!(ignored(&rules, "sub/keep.txt", false));
    assert!(!ignored(&rules, "sub/other.txt", false));
    assert!(!ignored(&rules, "a/sub/keep.txt", false));
    assert!(ignored(&rules, "top.txt", false));
    assert!(!ignored(&rules, "a/top.txt", false));
    assert!(!ignored(&[".shadowignore".into()], ".shadowignore", false));
}

#[test]
fn glob_does_not_blow_up() {
    let name = "a".repeat(60);
    let start = std::time::Instant::now();
    assert!(!glob(&format!("{}b", "a*".repeat(14)), &name));
    assert!(glob("a*a*a*", &name));
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn rules_survive_a_bom_and_a_stray_byte() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".shadowignore"),
        b"\xEF\xBB\xBFsecret.txt\r\n# caf\xE9\r\ndata/\r\n",
    )
    .unwrap();
    assert_eq!(ignore_rules(dir.path()), ["secret.txt", "data/"]);
}

#[test]
fn glob_wildcards() {
    assert!(glob("a?c*", "abcdef"));
    assert!(glob("*", "name"));
    assert!(!glob("*", "a/b"));
    assert!(!glob("a?", "a"));
}
