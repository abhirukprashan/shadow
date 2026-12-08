// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! Staging and atomic application of workspace changes into the project root.

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

use crate::co_w::cow::is_reserved;

/// Manifest keys come from a plain JSON file on disk, so treat them as
/// hostile until they pass this check.
pub fn sanitize_rel(rel: &str) -> Result<()> {
    use std::path::Component;

    let mut normals = 0usize;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(_) => normals += 1,
            _ => anyhow::bail!(
                "refusing unsafe path '{rel}': must be a clean relative path \
                 (no '..', '.', leading '/', or Windows-style prefixes)"
            ),
        }
    }
    if normals == 0 {
        anyhow::bail!("refusing unsafe path '{rel}': empty or non-relative");
    }
    if is_reserved(Path::new(rel)) {
        anyhow::bail!("refusing reserved engine path '{rel}'");
    }
    Ok(())
}

/// Replace `target` with `replacement` atomically when possible.
///
/// `replacement` must live on the same filesystem as `target`.
pub fn replace_path(replacement: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    if target.exists() {
        // Renaming over a file is atomic. Renaming over a non-empty directory is
        // not permitted, so fall back to a remove-then-rename.
        if target.is_dir() {
            fs::remove_dir_all(target)?;
        }
    }
    fs::rename(replacement, target).with_context(|| {
        format!(
            "moving {} into place at {}",
            replacement.display(),
            target.display()
        )
    })
}

/// Apply a specific set of relative paths from `staging` into `root` using
/// per-file atomic renames. Paths absent from `staging` are ignored.
pub fn apply_paths(staging: &Path, root: &Path, paths: &[String]) -> Result<usize> {
    let mut applied = 0usize;
    for rel in paths {
        sanitize_rel(rel)?;
        let source = staging.join(rel);
        // exists() follows symlinks, and a link in staging isn't a file we
        // want to promote.
        if !source
            .symlink_metadata()
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let target = root.join(rel);
        replace_path(&source, &target)?;
        applied += 1;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_path_overwrites_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t.txt");
        let repl = dir.path().join("r.txt");
        fs::write(&target, b"old").unwrap();
        fs::write(&repl, b"new").unwrap();
        replace_path(&repl, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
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
}
