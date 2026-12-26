// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Manifests: the hash and kind of every file in a tree.
//!
//! The one taken when a workspace is made is the merge base.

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
/// One leading out is never tracked: merging it could expose or overwrite files
/// elsewhere. So could a folder on the way that is itself a link.
pub fn link_stays_inside(root: &Path, rel: &Path, target: &Path) -> bool {
    stays_inside(root, rel, target, 8)
}

fn stays_inside(root: &Path, rel: &Path, target: &Path, depth: u32) -> bool {
    // `a/` and `a/.` go through `a`, though components() drops the end.
    let raw = target.as_os_str().as_encoded_bytes();
    let through = raw.ends_with(b"/") || raw.ends_with(b"/.");
    let mut cur = rel.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let mut parts = target.components().peekable();
    while let Some(c) = parts.next() {
        match c {
            Component::CurDir => continue,
            Component::ParentDir if cur.pop() => continue,
            Component::Normal(n) => cur.push(n),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
        let here = root.join(&cur);
        if !here.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            continue;
        }
        if depth == 0 || parts.peek().is_some() || through {
            return false;
        }
        // A link to a link: that one must stay inside too.
        return fs::read_link(&here).is_ok_and(|next| stays_inside(root, &cur, &next, depth - 1));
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

/// The first parent of `rel` below `root` that exists but is no real directory.
/// Going through a link could reach files outside the tree.
pub fn blocking_parent(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel_path(rel);
    rel.ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
        .find(|a| root.join(a).symlink_metadata().is_ok_and(|md| !md.is_dir()))
        .map(Path::to_path_buf)
}

/// Copy the file or link `rel` of the tree `from` to the same place below `to`.
pub fn copy_path(from: &Path, to: &Path, rel: &str) -> Result<()> {
    let rel = rel_path(rel);
    cow::clone_entry(&from.join(&rel), &to.join(&rel))
}

/// Describe those of `rels` that are files or links below `dir`, not through a link.
pub fn entries(dir: &Path, rels: &[String]) -> Result<Manifest> {
    let mut found = Manifest::new();
    for rel in rels {
        if blocking_parent(dir, rel).is_none()
            && let Some(entry) = entry(&dir.join(rel_path(rel)), rel)?
        {
            found.insert(rel.clone(), entry);
        }
    }
    Ok(found)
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
/// and describe the copy. A link out of the project is untracked: it is only copied to `ws`.
pub fn copy_entry(src: &Path, rel: &str, base: &Path, ws: &Path) -> Result<Option<FileEntry>> {
    let tracked = inspect(src, &rel_path(rel))?;
    let Some((md, kind)) = tracked else {
        cow::clone_entry(src, ws)?;
        return Ok(None);
    };
    if kind == Kind::Symlink {
        cow::clone_entry(src, base)?;
        cow::clone_entry(src, ws)?;
        return entry(base, rel);
    }
    let (hash, size) = if fs_utils::reflink(src, base).is_ok() {
        cow::clone_entry(base, ws)?;
        hash_file(base)?
    } else {
        let mut input =
            fs::File::open(src).with_context(|| format!("reading {}", src.display()))?;
        #[expect(clippy::disallowed_methods, reason = "a failed reflink leaves a file")]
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
    /// Read `rel` below `dir` without ever following a link.
    pub fn read(dir: &Path, rel: &str) -> Result<Option<Self>> {
        if blocking_parent(dir, rel).is_some() {
            return Ok(None);
        }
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
        fs_utils::refuse_link(dir)?;
        if let Some(parent) = blocking_parent(dir, rel) {
            anyhow::bail!(
                "cannot write '{rel}': '{}' is not a directory in {}",
                parent.display(),
                dir.display()
            );
        }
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
        fs::File::create_new(&path)
            .and_then(|mut file| file.write_all(&self.bytes))
            .with_context(|| format!("writing {}", path.display()))?;
        #[cfg(unix)]
        fs::set_permissions(
            &path,
            std::os::unix::fs::PermissionsExt::from_mode(self.mode),
        )?;
        Ok(())
    }
}

pub type Manifest = BTreeMap<String, FileEntry>;

/// The char that stands for byte 0 of a non-UTF-8 name.
#[cfg(unix)]
const RAW_BYTE: u32 = 0x10_FF00;

/// A relative path as a manifest key: `/` separators on Windows only, and no lossy names.
///
/// On Unix, each byte of a non-UTF-8 name maps to a private-use char (see [`rel_path`]).
#[cfg(unix)]
pub fn rel_name(rel: &Path) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut name = String::new();
    for chunk in rel.as_os_str().as_bytes().utf8_chunks() {
        for c in chunk.valid().chars() {
            if u32::from(c) >= RAW_BYTE {
                anyhow::bail!("'{}' uses a reserved character; rename it", rel.display());
            }
            name.push(c);
        }
        for &b in chunk.invalid() {
            name.push(char::from_u32(RAW_BYTE + u32::from(b)).context("no such character")?);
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
        let raw = u32::from(c).checked_sub(RAW_BYTE);
        match raw.and_then(|byte| u8::try_from(byte).ok()) {
            Some(byte) => bytes.push(byte),
            None => bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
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

/// The manifest of the tree at `root`.
pub fn compute(root: &Path) -> Result<Manifest> {
    compute_with(root, None)
}

/// Like [`compute`], but a file whose size and modified time match its entry in `known`
/// keeps that entry unhashed.
// shortcut: an edit that keeps size and mtime is missed, fine for a count
fn compute_with(root: &Path, known: Option<&Manifest>) -> Result<Manifest> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    #[serde(rename = "change")]
    pub kind: ChangeKind,
}

/// Whether two entries have the same content and kind.
pub(crate) fn same(a: &FileEntry, b: &FileEntry) -> bool {
    a.hash == b.hash && a.kind == b.kind
}

pub fn diff(base: &Manifest, other: &Manifest) -> Vec<Change> {
    let change = |path: &String, kind| Change {
        path: path.clone(),
        kind,
    };
    let mut changes: Vec<Change> = other
        .iter()
        .filter_map(|(path, entry)| match base.get(path) {
            None => Some(change(path, ChangeKind::Added)),
            Some(old) if !same(old, entry) => Some(change(path, ChangeKind::Modified)),
            Some(_) => None,
        })
        .collect();
    let gone = base.keys().filter(|path| !other.contains_key(*path));
    changes.extend(gone.map(|path| change(path, ChangeKind::Deleted)));
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    changes
}

/// The baseline manifest as recorded, with the paths ignored since then.
pub fn recorded_baseline(ws_dir: &Path) -> Result<Manifest> {
    let raw = fs::read(ws_dir.join(BASELINE_FILE))
        .with_context(|| format!("missing baseline manifest in {}", ws_dir.display()))?;
    Ok(serde_json::from_slice(&raw)?)
}

/// Record `manifest` as the baseline of the workspace at `ws_dir`.
pub fn write_baseline(ws_dir: &Path, manifest: &Manifest) -> Result<()> {
    let json = serde_json::to_vec(manifest)?;
    Ok(fs_utils::write_atomic(&ws_dir.join(BASELINE_FILE), &json)?)
}

/// The baseline without folders that are no longer tracked: their files would look
/// deleted, and a merge would delete them from the project.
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
mod tests;
