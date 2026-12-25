// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Putting staged files in place, one atomic rename each.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::co_w::cow::{is_reserved, short_alias};
use crate::co_w::fs_utils::retry_busy;
use crate::engine::snapshot::{self, FileEntry, rel_path};

/// A change that is ready to go into a tree.
#[derive(Debug, Clone, Default)]
pub struct Staged {
    /// Holds the files to write, on the same filesystem as the tree.
    pub dir: PathBuf,
    pub writes: Vec<String>,
    pub deletes: Vec<String>,
}

/// Refuse a path that leaves its tree: manifests are plain files anyone can edit.
pub fn sanitize_rel(rel: &str) -> Result<()> {
    use std::path::Component;

    // A hand-made key could hide '/', '..' or NUL in the stand-ins for raw bytes.
    if cfg!(unix) && snapshot::rel_name(&rel_path(rel)).ok().as_deref() != Some(rel) {
        anyhow::bail!("refusing unsafe path '{rel}'");
    }
    let mut names = 0;
    for part in Path::new(rel).components() {
        let Component::Normal(name) = part else {
            anyhow::bail!(
                "refusing unsafe path '{rel}': must be a clean relative path \
                 (no '..', '.', leading '/', or Windows-style prefixes)"
            );
        };
        anyhow::ensure!(
            !(cfg!(windows) && has_other_spelling(&name.to_string_lossy())),
            "refusing unsafe path '{rel}'"
        );
        names += 1;
    }
    anyhow::ensure!(
        names > 0,
        "refusing unsafe path '{rel}': empty or non-relative"
    );
    if is_reserved(Path::new(rel)) {
        anyhow::bail!("refusing reserved engine path '{rel}'");
    }
    Ok(())
}

/// Windows also finds a file under other spellings of its name: `SHADOW~2` can be `.shadow`.
fn has_other_spelling(name: &str) -> bool {
    name.contains(':') || name.ends_with(['.', ' ']) || short_alias(name, ".git")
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

/// The file at `rel` below `root` as it is now, if there is one.
pub fn current(root: &Path, rel: &str) -> Result<Option<FileEntry>> {
    match occupied(root, rel) {
        true => snapshot::entry(&root.join(rel_path(rel)), rel),
        false => Ok(None),
    }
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

/// Whether a program has the file `path` open for writing.
#[cfg(windows)]
fn is_open(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_READ: u32 = 1;
    const SHARING_VIOLATION: i32 = 32;
    let open = fs::File::options()
        .read(true)
        .share_mode(SHARE_READ)
        .open(path);
    open.is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
}

#[cfg(not(windows))]
fn is_open(_: &Path) -> bool {
    false
}

/// Windows, unlike Unix, does not replace a read-only file.
#[cfg(windows)]
fn make_writable(path: &Path) -> Result<()> {
    if let Ok(md) = path.symlink_metadata()
        && md.permissions().readonly()
    {
        let mut permissions = md.permissions();
        #[allow(clippy::permissions_set_readonly_false)] // Windows only
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn make_writable(_: &Path) -> Result<()> {
    Ok(())
}

impl Staged {
    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.writes.iter().chain(&self.deletes)
    }

    /// Refuse links that would lead out of `root` once written there.
    pub fn check_links(&self, root: &Path) -> Result<()> {
        for rel in &self.writes {
            let staged = self.dir.join(rel_path(rel));
            if staged.symlink_metadata().is_ok_and(|md| md.is_symlink()) {
                let target = fs::read_link(&staged)?;
                anyhow::ensure!(
                    snapshot::link_stays_inside(root, &rel_path(rel), &target),
                    "'{rel}' is a link that would lead out of {} through a link there; nothing was changed",
                    root.display()
                );
            }
        }
        Ok(())
    }

    /// Refuse files that a program is writing: after the rename it would write to the old copy.
    pub fn check_not_open(&self, root: &Path) -> Result<()> {
        for rel in self.paths() {
            anyhow::ensure!(
                !is_open(&root.join(rel_path(rel))),
                "'{rel}' is open for writing in another program; nothing was changed, try again"
            );
        }
        Ok(())
    }

    /// Refuse when a path below `root` is no longer as the merge `seen` it: that edit would be lost.
    pub fn check_unchanged(
        &self,
        root: &Path,
        seen: &BTreeMap<String, Option<FileEntry>>,
    ) -> Result<()> {
        for rel in self.paths() {
            let now = current(root, rel)?;
            anyhow::ensure!(
                seen.get(rel).is_none_or(|was| *was == now),
                "'{rel}' changed in the project during the merge; nothing was merged, try again"
            );
        }
        Ok(())
    }

    /// Check that [`Staged::apply`] can go through, before anything is touched.
    pub fn check(&self, root: &Path) -> Result<()> {
        for rel in self.paths() {
            sanitize_rel(rel)?;
            check_not_in_use(&root.join(rel_path(rel)))?;
        }
        let deleted: BTreeSet<PathBuf> = self.deletes.iter().map(|rel| rel_path(rel)).collect();
        self.writes
            .iter()
            .try_for_each(|rel| check_room(root, rel, &deleted))
    }

    /// Delete what is to go from `root`, then move the files in, one atomic rename each.
    pub fn apply(&self, root: &Path) -> Result<()> {
        self.check(root)?;
        for rel in self.deletes.iter().filter(|rel| occupied(root, rel)) {
            retry_busy(|| fs::remove_file(root.join(rel_path(rel))))
                .with_context(|| format!("deleting '{rel}'"))?;
        }
        for rel in &self.writes {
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
            make_writable(&target)?;
            let staged = self.dir.join(rel_path(rel));
            // A copy keeps its old time, and build tools would then miss the change. Not through
            // a link: that would touch, or fail on, whatever it points to.
            if staged.symlink_metadata().is_ok_and(|md| md.is_file()) {
                touch_now(&staged).with_context(|| format!("timing '{rel}'"))?;
            }
            retry_busy(|| fs::rename(&staged, &target))
                .with_context(|| format!("moving '{rel}' into place"))?;
        }
        for rel in &self.writes {
            anyhow::ensure!(
                root.join(rel_path(rel)).symlink_metadata().is_ok(),
                "'{rel}' is missing after the merge"
            );
        }
        Ok(())
    }
}

/// Fail if something that is not `deleted` is in the way of writing `rel` below `root`.
fn check_room(root: &Path, rel: &str, deleted: &BTreeSet<PathBuf>) -> Result<()> {
    let stays = |path: &PathBuf| !deleted.contains(path);
    if let Some(parent) = blocking_parent(root, rel).filter(stays) {
        anyhow::bail!(
            "cannot write '{rel}': '{}' is not a directory in {}",
            parent.display(),
            root.display()
        );
    }
    if let Some(other) = other_spelling(root, rel).filter(stays) {
        anyhow::bail!(
            "cannot write '{rel}': '{}' already exists, and Windows treats both as the same name",
            other.display()
        );
    }
    let target = root.join(rel_path(rel));
    if !target.symlink_metadata().is_ok_and(|md| md.is_dir()) {
        return Ok(());
    }
    for entry in WalkDir::new(&target) {
        let entry = entry?;
        let inside = entry.path().strip_prefix(root)?;
        anyhow::ensure!(
            entry.file_type().is_dir() || deleted.contains(inside),
            "cannot replace directory '{rel}' with a file: it still contains '{}'",
            inside.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
