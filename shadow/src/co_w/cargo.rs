// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Gives a workspace the dependencies that Cargo already compiled in the
//! project, so that its first build does not compile them again.

use crate::co_w::cow;
use anyhow::Result;
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// The directory below `target/` that `cargo <args>` builds in.
fn profile_dir(args: &[String]) -> &str {
    let bench = args.first().is_some_and(|a| a == "bench");
    let mut args = args.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        let profile = match arg.as_str() {
            "--release" | "-r" => "release",
            "--profile" => args.next().map_or("dev", String::as_str),
            other => match other.strip_prefix("--profile=") {
                Some(profile) => profile,
                None => continue,
            },
        };
        return match profile {
            "dev" | "test" => "debug",
            "bench" => "release",
            other => other,
        };
    }
    // `cargo bench` builds with the release profile unless told otherwise.
    if bench { "release" } else { "debug" }
}

/// The `Cargo.toml` that `args` name, `Cargo.toml` by default.
fn manifest_arg(args: &[String]) -> &str {
    args.iter()
        .enumerate()
        .find_map(|(i, a)| {
            a.strip_prefix("--manifest-path=").or_else(|| {
                (a == "--manifest-path")
                    .then_some(i + 1)
                    .and_then(|j| args.get(j))
                    .map(String::as_str)
            })
        })
        .unwrap_or("Cargo.toml")
}

/// Whether `args` build for another target, whose output is not in `target/<profile>`.
fn targets_other(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--target" || a.starts_with("--target="))
}

/// The packages in a `Cargo.lock` whose source is in the project or otherwise
/// on this computer, so that it may differ between workspaces.
fn local_packages(lock: &str) -> Vec<String> {
    lock.split("[[package]]")
        .skip(1)
        .filter(|package| !package.contains("\nsource = "))
        .filter_map(|package| package.split("name = \"").nth(1)?.split('"').next())
        .map(|name| name.replace('-', "_"))
        .collect()
}

fn is_hash(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether Cargo's file or directory `name` belongs to one of `packages`. It is
/// called `<package>`, `<package>-<hash>` or `lib<package>-<hash>.<extension>`.
fn belongs_to(name: &str, packages: &[String]) -> bool {
    let without_hash = match name.rsplit_once('-') {
        Some((package, rest)) if is_hash(rest.split('.').next().unwrap_or(rest)) => package,
        _ => name,
    };
    [name, without_hash].iter().any(|n| {
        let n = n.replace('-', "_");
        packages
            .iter()
            .any(|p| *p == n || n.strip_prefix("lib") == Some(p))
    })
}

/// Largest amount of compiled dependencies copied into one workspace.
const MAX_REUSE_BYTES: u64 = 2 << 30;

fn check_reuse_size(total: u64) -> Result<()> {
    if total > MAX_REUSE_BYTES {
        anyhow::bail!(
            "they take {:.1} GB; run `cargo clean` in the project and build once to drop old ones",
            total as f64 / 1e9
        );
    }
    Ok(())
}

/// Copy the compiled dependencies for `cargo <args>` from the project `root` to
/// `target`, the target directory of the workspace `ws`, unless it has some.
///
/// The project's own packages are left out, so Cargo always compiles those.
/// Returns whether anything was copied.
pub fn reuse_dependencies(root: &Path, ws: &Path, target: &Path, args: &[String]) -> Result<bool> {
    let package = Path::new(manifest_arg(args))
        .parent()
        .unwrap_or(Path::new(""));
    let profile = profile_dir(args);
    let (from, to) = (
        root.join(package).join("target").join(profile),
        target.join(profile),
    );
    if targets_other(args) || package.is_absolute() || to.exists() || !from.is_dir() {
        return Ok(false);
    }
    let mut local = Vec::new();
    for dir in [root, ws] {
        let Ok(lock) = fs::read_to_string(dir.join(package).join("Cargo.lock")) else {
            return Ok(false);
        };
        local.extend(local_packages(&lock));
    }

    // Cargo holds one of these while it builds, when files may be incomplete.
    let mut locks = Vec::new();
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        if let Ok(file) = fs::File::open(from.join(name)) {
            if file.try_lock_shared().is_err() {
                return Ok(false);
            }
            locks.push(file);
        }
    }

    let (mut files, mut total) = (Vec::new(), 0);
    for dir in [".fingerprint", "build", "deps"] {
        let walk = WalkDir::new(from.join(dir)).into_iter().filter_entry(|e| {
            e.depth() != 1 || !belongs_to(&e.file_name().to_string_lossy(), &local)
        });
        for entry in walk
            .filter_map(|e| e.ok())
            .filter(|e| !e.file_type().is_dir())
        {
            files.push(entry.path().strip_prefix(&from)?.to_path_buf());
            total += entry.metadata()?.len();
        }
    }
    if files.is_empty() {
        return Ok(false);
    }
    check_reuse_size(total)?;

    // Renamed once complete, so an interrupted copy is never built upon.
    let partial = target.join(".shadow-partial");
    let _ = fs::remove_dir_all(&partial);
    let copied = files
        .par_iter()
        .try_for_each(|rel: &PathBuf| copy(&from.join(rel), &partial.join(rel)))
        .and_then(|()| Ok(fs::rename(&partial, &to)?));
    if copied.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    copied.map(|()| true)
}

/// Copy a file with its modification time, by which Cargo tells what is outdated.
fn copy(src: &Path, dst: &Path) -> Result<()> {
    cow::clone_entry(src, dst)?;
    let md = src.symlink_metadata()?;
    // Windows copies the time along.
    if cfg!(unix) && md.is_file() {
        fs::File::open(dst)?.set_modified(md.modified()?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
