// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;

const LOCK: &str = "version = 4\n\n[[package]]\nname = \"my-app\"\nversion = \"0.1.0\"\n\n\
        [[package]]\nname = \"my-app-macros\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\n";

fn write(path: PathBuf) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "x").unwrap();
}

#[test]
fn finds_the_profile() {
    let dir = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        profile_dir(&args).to_string()
    };
    assert_eq!(dir(&["build"]), "debug");
    assert_eq!(dir(&["test", "--profile", "test"]), "debug");
    assert_eq!(dir(&["build", "-r"]), "release");
    assert_eq!(dir(&["build", "--profile=small"]), "small");
    assert_eq!(dir(&["run", "--", "--release"]), "debug");
}

#[test]
fn refuses_to_copy_more_than_the_limit() {
    assert!(check_reuse_size(MAX_REUSE_BYTES).is_ok());
    let err = check_reuse_size(MAX_REUSE_BYTES + 1).unwrap_err();
    assert!(err.to_string().contains("cargo clean"), "{err}");
}

#[test]
fn copies_dependencies_but_never_the_projects_own_packages() {
    let dir = tempfile::tempdir().unwrap();
    let (root, ws) = (dir.path().join("root"), dir.path().join("ws"));
    for dir in [&root, &ws] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("Cargo.lock"), LOCK).unwrap();
    }
    let debug = root.join("target/debug");
    // The second and third are how newer versions of Cargo name them.
    let own = [
        ".fingerprint/my-app-0123456789abcdef/bin",
        "build/my-app/0123/fingerprint/bin",
        "deps/libmy_app-0123456789abcdef.rlib",
    ];
    let others = [
        ".fingerprint/my-app-macros-0123456789abcdef/lib",
        "build/my-app-macros/0123/out/lib",
        "deps/libmy_app_macros-0123456789abcdef.rlib",
    ];
    for rel in own.iter().chain(&others) {
        write(debug.join(rel));
    }
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(9999);
    let file = fs::File::options()
        .write(true)
        .open(debug.join(others[2]))
        .unwrap();
    file.set_modified(old).unwrap();
    drop(file);

    let target = ws.join("out");
    let args = ["build".to_string()];
    // Nothing is taken while the project is being built.
    let lock = fs::File::create(debug.join(".cargo-lock")).unwrap();
    lock.lock().unwrap();
    assert!(!reuse_dependencies(&root, &ws, &target, &args).unwrap());
    drop(lock);

    assert!(reuse_dependencies(&root, &ws, &target, &args).unwrap());
    for rel in own {
        assert!(!target.join("debug").join(rel).exists(), "{rel}");
    }
    for rel in others {
        assert!(target.join("debug").join(rel).exists(), "{rel}");
    }
    let time = |path: PathBuf| fs::metadata(path).unwrap().modified().unwrap();
    assert_eq!(
        time(target.join("debug").join(others[2])),
        time(debug.join(others[2]))
    );
    // The workspace has its own now.
    assert!(!reuse_dependencies(&root, &ws, &target, &args).unwrap());
}

fn argv(args: &str) -> Vec<String> {
    args.split_whitespace().map(String::from).collect()
}

#[test]
fn bare_bench_uses_the_release_profile() {
    assert_eq!(profile_dir(&argv("bench")), "release");
    assert_eq!(profile_dir(&argv("build")), "debug");
    assert_eq!(profile_dir(&argv("bench --profile dev")), "debug");
}

#[test]
fn manifest_path_accepts_both_spellings() {
    assert_eq!(
        manifest_arg(&argv("build --manifest-path=sub/Cargo.toml")),
        "sub/Cargo.toml"
    );
    assert_eq!(
        manifest_arg(&argv("build --manifest-path sub/Cargo.toml")),
        "sub/Cargo.toml"
    );
    assert_eq!(manifest_arg(&argv("build")), "Cargo.toml");
}

#[test]
fn explicit_targets_are_not_reused() {
    assert!(targets_other(&argv(
        "build --target x86_64-unknown-linux-gnu"
    )));
    assert!(targets_other(&argv("build --target=wasm32-wasip1")));
    assert!(!targets_other(&argv("build --release")));
}
