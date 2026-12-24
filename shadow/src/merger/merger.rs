// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Staging and atomic application of workspace changes into the project root.

use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::co_w::cow::{is_reserved, short_alias};
use crate::co_w::fs_utils::retry_busy;
use crate::engine::snapshot::{self, rel_path};

/// Manifest keys come from a plain JSON file on disk, so treat them as
/// hostile until they pass this check.
pub fn sanitize_rel(rel: &str) -> Result<()> {
    use std::path::Component;

    // A hand-made key could hide '/', '..' or NUL in the stand-ins for raw bytes.
    if cfg!(unix) && snapshot::rel_name(&rel_path(rel)).ok().as_deref() != Some(rel) {
        anyhow::bail!("refusing unsafe path '{rel}'");
    }
    let mut normals = 0usize;
    for comp in Path::new(rel).components() {
        match comp {
            // Other spellings of a name on Windows: `SHADOW~2` can be `.shadow`.
            Component::Normal(name)
                if cfg!(windows)
                    && (name.to_string_lossy().contains(':')
                        || name.to_string_lossy().ends_with(['.', ' '])
                        || short_alias(&name.to_string_lossy(), ".git")) =>
            {
                anyhow::bail!("refusing unsafe path '{rel}'")
            }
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

/// Refuse staged links that would lead out of `root` once written there.
pub fn check_links(staging: &Path, root: &Path, writes: &[String]) -> Result<()> {
    for rel in writes {
        let staged = staging.join(rel_path(rel));
        if staged.symlink_metadata().is_ok_and(|md| md.is_symlink()) {
            let target = fs::read_link(&staged)?;
            if !snapshot::link_stays_inside(root, &rel_path(rel), &target) {
                anyhow::bail!(
                    "'{rel}' is a link that would lead out of {} through a link there; nothing was changed",
                    root.display()
                );
            }
        }
    }
    Ok(())
}

/// The first parent of `rel` below `root` that exists but is no real directory.
/// Going through a symlink could touch files outside the project.
fn blocking_parent(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel_path(rel);
    rel.ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
        .find(|a| root.join(a).symlink_metadata().is_ok_and(|md| !md.is_dir()))
        .map(Path::to_path_buf)
}

/// On Windows, the name under which the file `rel` is really stored below
/// `root` when that differs, usually in upper and lower case.
fn other_spelling(root: &Path, rel: &str) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let found = root.join(rel).canonicalize().ok()?;
    let found = found.strip_prefix(root.canonicalize().ok()?).ok()?;
    (found != Path::new(rel)).then(|| found.to_path_buf())
}

/// Fail if another program keeps the file `path` from being replaced.
fn check_not_in_use(path: &Path) -> Result<()> {
    #[cfg(windows)]
    if path.symlink_metadata().is_ok_and(|md| md.is_file()) {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        retry_busy(|| fs::File::options().access_mode(DELETE).open(path)).with_context(|| {
            format!(
                "'{}' is in use; close the program using it and try again",
                path.display()
            )
        })?;
    }
    let _ = path;
    Ok(())
}

/// Whether `rel` exists below `root` as something other than a directory.
pub fn occupied(root: &Path, rel: &str) -> bool {
    blocking_parent(root, rel).is_none()
        && other_spelling(root, rel).is_none()
        && root
            .join(rel_path(rel))
            .symlink_metadata()
            .is_ok_and(|md| !md.is_dir())
}

/// Check that [`apply`] can go through, before anything is touched.
pub fn check(root: &Path, writes: &[String], deletes: &[String]) -> Result<()> {
    for rel in writes.iter().chain(deletes) {
        sanitize_rel(rel)?;
        check_not_in_use(&root.join(rel_path(rel)))?;
    }
    let deleted: BTreeSet<PathBuf> = deletes.iter().map(|rel| rel_path(rel)).collect();
    for rel in writes {
        if let Some(parent) = blocking_parent(root, rel)
            && !deleted.contains(&parent)
        {
            anyhow::bail!(
                "cannot write '{rel}': '{}' is not a directory in {}",
                parent.display(),
                root.display()
            );
        }
        if let Some(other) = other_spelling(root, rel)
            && !deleted.contains(other.as_path())
        {
            anyhow::bail!(
                "cannot write '{rel}': '{}' already exists, and Windows treats both as the same \
                 name",
                other.display()
            );
        }
        let target = root.join(rel_path(rel));
        if !target.symlink_metadata().is_ok_and(|md| md.is_dir()) {
            continue;
        }
        for entry in WalkDir::new(&target) {
            let entry = entry?;
            let inside = entry.path().strip_prefix(root)?;
            if !entry.file_type().is_dir() && !deleted.contains(inside) {
                anyhow::bail!(
                    "cannot replace directory '{rel}' with a file: it still contains '{}'",
                    inside.display()
                );
            }
        }
    }
    Ok(())
}

/// Set a file's modified time to now, also when it is read-only.
fn touch_now(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        fs::File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = fs::File::open(path)?;
    file.set_modified(std::time::SystemTime::now())?;
    Ok(())
}

/// Refuse files another program has open for writing: a rename would leave it writing into the old copy.
#[cfg(windows)]
pub fn check_not_open(root: &Path, writes: &[String]) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    for rel in writes {
        let target = root.join(rel_path(rel));
        let open = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&target);
        if open.is_err_and(|e| e.raw_os_error() == Some(32)) {
            anyhow::bail!(
                "'{rel}' is open for writing in another program; nothing was changed, try again"
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn check_not_open(_: &Path, _: &[String]) -> Result<()> {
    Ok(())
}

/// Delete `deletes` from `root`, then move `writes` from `staging` into it, one
/// atomic rename per file. `staging` must be on the same filesystem.
pub fn apply(staging: &Path, root: &Path, writes: &[String], deletes: &[String]) -> Result<()> {
    check(root, writes, deletes)?;
    for rel in deletes {
        if occupied(root, rel) {
            retry_busy(|| fs::remove_file(root.join(rel_path(rel))))
                .with_context(|| format!("deleting '{rel}'"))?;
        }
    }
    for rel in writes {
        let target = root.join(rel_path(rel));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if target.symlink_metadata().is_ok_and(|md| md.is_dir()) {
            // `check` made sure only empty directories are left in here.
            for dir in WalkDir::new(&target).contents_first(true) {
                fs::remove_dir(dir?.path())?;
            }
        }
        // Unlike Unix, Windows does not replace a read-only file.
        #[cfg(windows)]
        if let Ok(md) = target.symlink_metadata()
            && md.permissions().readonly()
        {
            let mut permissions = md.permissions();
            #[allow(clippy::permissions_set_readonly_false)] // Windows only
            permissions.set_readonly(false);
            fs::set_permissions(&target, permissions)?;
        }
        // A copy keeps its old time, and build tools would then miss the change.
        let staged = staging.join(rel_path(rel));
        // Not through a link: that would touch, or fail on, whatever it points to.
        if staged.symlink_metadata().is_ok_and(|md| md.is_file()) {
            touch_now(&staged).with_context(|| format!("timing '{rel}'"))?;
        }
        retry_busy(|| fs::rename(&staged, &target))
            .with_context(|| format!("moving '{rel}' into place"))?;
    }
    for rel in writes {
        let target = root.join(rel_path(rel));
        anyhow::ensure!(
            target.symlink_metadata().is_ok(),
            "'{rel}' is missing after the merge"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
}
