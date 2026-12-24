// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Content manifests used for fast diffing, 3-way comparison and conflict
//! detection.
//!
//! A manifest is a map of workspace-relative path -> [`FileEntry`] capturing a
//! file's size and content hash. The manifest taken at workspace creation time
//! acts as the 3-way merge *base*, while a freshly computed manifest supplies
//! "ours" (workspace) and "theirs" (project root).

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::co_w::cow;
use crate::co_w::fs_utils;
use crate::engine::workspace::BASELINE_FILE;
use crate::utils::fs::hash_file;

/// What a tracked path is. Like Git, only the executable bit of a file's mode
/// counts as a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Kind {
    #[default]
    File,
    Executable,
    Symlink,
}

/// Metadata about a single tracked file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub size: u64,
    /// For a symlink, the hash of its target path.
    pub hash: String,
    /// Missing in baselines written by older versions.
    #[serde(default)]
    pub kind: Kind,
    /// Modified time (ns) of the workspace copy when the baseline was made; lets `status` skip hashing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<u64>,
}

/// A tracked path's content, as used while merging.
#[derive(Debug, Clone)]
pub struct Blob {
    pub kind: Kind,
    /// File content, or a symlink's target path.
    pub bytes: Vec<u8>,
    /// Full permission bits: kept when writing, ignored when comparing.
    pub mode: u32,
}

impl PartialEq for Blob {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.bytes == other.bytes
    }
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
fn mode_of(md: &Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&md.permissions()) & 0o777
}

#[cfg(not(unix))]
fn mode_of(_: &Metadata) -> u32 {
    0o644
}

/// Whether the link at `rel` below `root` pointing at `target` stays inside `root`.
///
/// Links leading out are never tracked: promoting one could expose or overwrite
/// files elsewhere. A folder on the way that is itself a link could lead
/// elsewhere, so none but the last component may be one.
pub fn link_stays_inside(root: &Path, rel: &Path, target: &Path) -> bool {
    stays_inside(root, rel, target, 8)
}

fn stays_inside(root: &Path, rel: &Path, target: &Path, depth: u32) -> bool {
    // `a/` and `a/.` go through `a`, though components() drops the end.
    let raw = target.as_os_str().as_encoded_bytes();
    let through = raw.ends_with(b"/") || raw.ends_with(b"/.");
    let mut cur = rel.parent().unwrap_or(Path::new("")).to_path_buf();
    let mut parts = target.components().peekable();
    while let Some(c) = parts.next() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !cur.pop() {
                    return false;
                }
            }
            Component::Normal(n) => {
                cur.push(n);
                let here = root.join(&cur);
                if here.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                    if depth == 0 || parts.peek().is_some() || through {
                        return false;
                    }
                    // A link to a link: that one must stay inside too.
                    match fs::read_link(&here) {
                        Ok(next) if stays_inside(root, &cur, &next, depth - 1) => {}
                        _ => return false,
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

/// The tree that `rel` is in, where `path` is `rel` below it.
fn tree_of<'a>(path: &'a Path, rel: &Path) -> &'a Path {
    path.ancestors()
        .nth(rel.components().count())
        .unwrap_or(path)
}

/// The metadata and kind of `path`, or `None` when it is absent or untracked
/// (a directory, a device, a link out of the project).
fn inspect(path: &Path, rel: &Path) -> Result<Option<(Metadata, Kind)>> {
    let md = match fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let kind = if md.is_file() {
        if mode_of(&md) & 0o100 != 0 {
            Kind::Executable
        } else {
            Kind::File
        }
    } else if cfg!(unix)
        && md.is_symlink()
        && link_stays_inside(tree_of(path, rel), rel, &fs::read_link(path)?)
    {
        Kind::Symlink
    } else {
        return Ok(None);
    };
    Ok(Some((md, kind)))
}

fn link_bytes(path: &Path) -> Result<Vec<u8>> {
    Ok(fs::read_link(path)?.into_os_string().into_encoded_bytes())
}

/// Describe the file or link at `path`, which is `rel` within its tree.
pub fn entry(path: &Path, rel: &str) -> Result<Option<FileEntry>> {
    let Some((_, kind)) = inspect(path, &rel_path(rel))? else {
        return Ok(None);
    };
    let (hash, size) = if kind == Kind::Symlink {
        let target = link_bytes(path)?;
        (sha256(&target), target.len() as u64)
    } else {
        hash_file(path).with_context(|| format!("reading {}", path.display()))?
    };
    Ok(Some(FileEntry {
        size,
        hash,
        kind,
        mtime: None,
    }))
}

/// Permission bits of the tracked file at `rel` below `dir`. Links have none of their own.
pub fn mode(dir: &Path, rel: &str) -> Result<Option<u32>> {
    let rel = rel_path(rel);
    Ok(inspect(&dir.join(&rel), &rel)?
        .filter(|(_, kind)| *kind != Kind::Symlink)
        .map(|(md, _)| mode_of(&md)))
}

/// Copy the file or link at `src` to `base` and `ws`, reading it only once,
/// and describe the copy. Links out of the project are copied but not described.
pub fn copy_entry(src: &Path, rel: &str, base: &Path, ws: &Path) -> Result<Option<FileEntry>> {
    let tracked = inspect(src, &rel_path(rel))?;
    let Some((md, kind)) = tracked.filter(|(_, kind)| *kind != Kind::Symlink) else {
        cow::clone_entry(src, base)?;
        cow::clone_entry(src, ws)?;
        return entry(base, rel);
    };
    let (hash, size) = if fs_utils::reflink(src, base).is_ok() {
        cow::clone_entry(base, ws)?;
        hash_file(base)?
    } else {
        let mut input =
            fs::File::open(src).with_context(|| format!("reading {}", src.display()))?;
        let (mut a, mut b) = (fs::File::create(base)?, fs::File::create(ws)?);
        let (mut hasher, mut size) = (Sha256::new(), 0u64);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            a.write_all(&buf[..n])?;
            b.write_all(&buf[..n])?;
            size += n as u64;
        }
        for file in [&a, &b] {
            file.set_permissions(md.permissions())?;
        }
        (format!("{:x}", hasher.finalize()), size)
    };
    let mtime = fs::metadata(ws).ok().and_then(mtime_ns);
    Ok(Some(FileEntry {
        size,
        hash,
        kind,
        mtime,
    }))
}

impl Blob {
    /// Read `rel` below `dir` without ever following a link at `rel`.
    pub fn read(dir: &Path, rel: &str) -> Result<Option<Self>> {
        let rel = rel_path(rel);
        let path = dir.join(&rel);
        let Some((md, kind)) = inspect(&path, &rel)? else {
            return Ok(None);
        };
        let bytes = if kind == Kind::Symlink {
            link_bytes(&path)?
        } else {
            fs::read(&path).with_context(|| format!("reading {}", path.display()))?
        };
        Ok(Some(Self {
            kind,
            bytes,
            mode: mode_of(&md),
        }))
    }

    /// Write to `rel` below `dir`, replacing a file or link already there.
    pub fn write(&self, dir: &Path, rel: &str) -> Result<()> {
        let path = dir.join(rel_path(rel));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating directory {}", parent.display()))?;
        }
        if path.symlink_metadata().is_ok() {
            fs::remove_file(&path)?;
        }
        #[cfg(unix)]
        if self.kind == Kind::Symlink {
            use std::os::unix::ffi::OsStrExt;
            let target = std::ffi::OsStr::from_bytes(&self.bytes);
            return fs_utils::make_symlink(Path::new(target), &path);
        }
        fs::write(&path, &self.bytes).with_context(|| format!("writing {}", path.display()))?;
        #[cfg(unix)]
        fs::set_permissions(
            &path,
            std::os::unix::fs::PermissionsExt::from_mode(self.mode),
        )?;
        Ok(())
    }
}

pub type Manifest = BTreeMap<String, FileEntry>;

/// A relative path as a manifest key: `/` separators on Windows only, and no lossy names.
///
/// On Unix, each byte of a non-UTF-8 name maps to a private-use char (see [`rel_path`]).
#[cfg(unix)]
pub fn rel_name(rel: &Path) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut name = String::new();
    for chunk in rel.as_os_str().as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            if (0x10FF00..=0x10FFFF).contains(&(c as u32)) {
                anyhow::bail!("'{}' uses a reserved character; rename it", rel.display());
            }
            name.push(c);
        }
        for &b in chunk.invalid() {
            name.push(char::from_u32(0x10FF00 + b as u32).unwrap());
        }
    }
    Ok(name)
}

#[cfg(not(unix))]
pub fn rel_name(rel: &Path) -> Result<String> {
    let name = rel.to_str().ok_or_else(|| {
        anyhow::anyhow!("'{}' is not a valid UTF-8 name; rename it", rel.display())
    })?;
    Ok(name.replace('\\', "/"))
}

/// The inverse of [`rel_name`]: the filesystem path of a manifest key.
#[cfg(unix)]
pub fn rel_path(rel: &str) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = Vec::with_capacity(rel.len());
    let mut buf = [0; 4];
    for c in rel.chars() {
        match c as u32 {
            n @ 0x10FF00..=0x10FFFF => bytes.push((n - 0x10FF00) as u8),
            _ => bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
        }
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&bytes))
}

#[cfg(not(unix))]
pub fn rel_path(rel: &str) -> PathBuf {
    PathBuf::from(rel)
}

/// Modified time in ns since the epoch.
fn mtime_ns(md: Metadata) -> Option<u64> {
    let t = md
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(t.as_nanos()).ok()
}

fn cached(known: Option<&Manifest>, rel: &str, path: &Path) -> Option<FileEntry> {
    let old = known?.get(rel)?;
    let md = fs::symlink_metadata(path).ok()?;
    let fresh = old.kind != Kind::Symlink
        && md.is_file()
        && md.len() == old.size
        // `chmod` leaves size and mtime alone.
        && (mode_of(&md) & 0o100 != 0) == (old.kind == Kind::Executable)
        && old.mtime.is_some()
        && mtime_ns(md) == old.mtime;
    fresh.then(|| old.clone())
}

/// Compute a manifest for the tree rooted at `root`, skipping engine-internal
/// files and directories.
///
/// The walk collects the file list serially (metadata-bound), then hashes
/// files in parallel across all cores. Each file is streamed through SHA-256
/// in 64 KiB chunks, so peak memory stays constant regardless of file size.
pub fn compute(root: &Path) -> Result<Manifest> {
    compute_with(root, None)
}

/// Like [`compute`], but a file whose size and modified time match its entry in `known`
/// keeps that entry unhashed.
// shortcut: an edit that keeps size and mtime is missed, fine for a count
fn compute_with(root: &Path, known: Option<&Manifest>) -> Result<Manifest> {
    let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
    if !root.exists() {
        return Ok(Manifest::new());
    }
    for entry in cow::walk(root) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = entry.path().strip_prefix(root)?;
        let rel_str = rel_name(rel)?;
        files.push((rel_str, entry.path().to_path_buf()));
    }

    let entries = files
        .par_iter()
        .filter_map(|(rel, path)| {
            match cached(known, rel, path).map_or_else(|| entry(path, rel), |e| Ok(Some(e))) {
                Ok(found) => found.map(|e| Ok((rel.clone(), e))),
                Err(e) => Some(Err(e)),
            }
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(entries.into_iter().collect())
}

/// The classification of a path between two manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
}

/// Whether two entries have the same content and kind.
pub(crate) fn same(a: &FileEntry, b: &FileEntry) -> bool {
    a.hash == b.hash && a.kind == b.kind
}

pub fn diff(base: &Manifest, other: &Manifest) -> Vec<Change> {
    let mut changes = Vec::new();
    for (path, entry) in other {
        match base.get(path) {
            None => changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Added,
            }),
            Some(old) if !same(old, entry) => changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Modified,
            }),
            _ => {}
        }
    }
    for path in base.keys() {
        if !other.contains_key(path) {
            changes.push(Change {
                path: path.clone(),
                kind: ChangeKind::Deleted,
            });
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    changes
}

/// The baseline manifest as recorded, with the paths ignored since then.
pub fn recorded_baseline(ws_dir: &Path) -> Result<Manifest> {
    let raw = fs::read(ws_dir.join(BASELINE_FILE))
        .with_context(|| format!("missing baseline manifest in {}", ws_dir.display()))?;
    Ok(serde_json::from_slice(&raw)?)
}

/// Load the baseline manifest recorded when the workspace was created.
///
/// Leaves out folders that are no longer tracked in the workspace, or their
/// files would look deleted and a merge would delete them from the project.
pub fn baseline(ws_dir: &Path) -> Result<Manifest> {
    let mut manifest = recorded_baseline(ws_dir)?;
    let rules = cow::ignore_rules(ws_dir);
    let mut seen = Default::default();
    manifest.retain(|rel, _| !cow::in_generated(ws_dir, &rules, rel, &mut seen));
    Ok(manifest)
}

/// What a workspace changed since its baseline, read from its files alone.
pub fn workspace_changes(ws_dir: &Path) -> Result<Vec<Change>> {
    Ok(diff(&baseline(ws_dir)?, &compute(ws_dir)?))
}

/// Like [`workspace_changes`], but skips hashing files that kept their size and modified time.
pub fn workspace_changes_quick(ws_dir: &Path) -> Result<Vec<Change>> {
    let base = baseline(ws_dir)?;
    Ok(diff(&base, &compute_with(ws_dir, Some(&base))?))
}

#[cfg(test)]
mod tests {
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
}
