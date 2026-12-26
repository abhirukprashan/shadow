// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Copying the project into a workspace, and what is left out.

use crate::co_w::fs_utils;
use crate::engine::snapshot::{self, Manifest};
use crate::utils::fs::canonicalize;
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Never copied into a workspace; see [`is_generated`] for folders that need a closer look.
pub const RESERVED_DIRS: &[&str] = &[
    ".shadow",
    ".shadow-workspaces",
    ".shadow-staging",
    ".shadow-artifacts",
    ".shadow-baseline",
    ".shadow-checkpoints",
    ".shadow-sync-sides",
    ".git",
    "node_modules",
];

/// Shadow's own files inside a workspace; never tracked.
pub const RESERVED_FILES: &[&str] = &[
    ".shadow-lock",
    ".shadow-baseline.json",
    ".shadow-sync-conflicts.json",
];

/// Fail if a file or folder that Shadow keeps in `dir` is a link.
pub fn refuse_own_links(dir: &Path) -> Result<()> {
    let own = RESERVED_DIRS.iter().chain(RESERVED_FILES);
    own.filter(|name| name.starts_with(".shadow"))
        .try_for_each(|name| fs_utils::refuse_link(&dir.join(name)))
}

/// Whether any part of `rel` is one of the names above.
pub fn is_reserved(rel: &Path) -> bool {
    rel.components().any(|c| {
        let name = c.as_os_str();
        is_temp_leftover(&name.to_string_lossy())
            || RESERVED_DIRS.iter().chain(RESERVED_FILES).any(|r| {
                name == *r
                    || cfg!(windows)
                        && (name.eq_ignore_ascii_case(r) || short_alias(&name.to_string_lossy(), r))
            })
    })
}

/// Whether `name` is a `write_atomic` temp file of an engine-internal name.
pub fn is_temp_leftover(name: &str) -> bool {
    name.ends_with(".tmp")
        && RESERVED_DIRS
            .iter()
            .chain(RESERVED_FILES)
            .chain(&["events.seq", "merge-queue.json"])
            .any(|r| name.starts_with(&format!("{r}.")))
}

/// Whether `name` can be the Windows 8.3 short name of `long` (`SHADOW~2` for
/// `.shadow`): writing through it on NTFS would reach `long` itself.
pub fn short_alias(name: &str, long: &str) -> bool {
    let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let Some((stem, digits)) = base.rsplit_once('~') else {
        return false;
    };
    if base.len() > 8
        || ext.len() > 3
        || digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let stem = stem.to_ascii_uppercase();
    // Windows drops dots and spaces, then takes the first letters, or with many
    // similar names two letters and four hex digits.
    let plain: String = long
        .chars()
        .filter(|c| !matches!(c, '.' | ' '))
        .collect::<String>()
        .to_ascii_uppercase();
    !stem.is_empty()
        && (plain.starts_with(&stem)
            || stem.len() == 6
                && stem.split_at_checked(2).is_some_and(|(start, hex)| {
                    plain.starts_with(start) && hex.bytes().all(|b| b.is_ascii_hexdigit())
                }))
}

/// Folders that tools fill with caches and build output.
const GENERATED_DIRS: &[&str] = &[
    "__pycache__",
    ".gradle",
    ".next",
    ".nuxt",
    ".parcel-cache",
    ".svelte-kit",
    ".tox",
    ".turbo",
];

/// Whether `dir` holds dependencies, caches or build output.
///
/// `dist`, `build` and `vendor` are often source, so they do not count, and `target`
/// counts only next to a build file.
fn is_generated(dir: &Path) -> bool {
    let named = |name: &str| dir.file_name().is_some_and(|n| n == name);
    GENERATED_DIRS.iter().any(|name| named(name))
        || dir.join("CACHEDIR.TAG").exists()
        // A Python virtual environment, whatever it is called.
        || dir.join("pyvenv.cfg").exists()
        || named("target")
            && ["Cargo.toml", "pom.xml", "build.sbt"]
                .iter()
                .any(|f| dir.with_file_name(f).exists())
}

/// Rules from `<root>/.shadowignore`: one per line, no `!` negation and no `**`.
pub fn ignore_rules(root: &Path) -> Vec<String> {
    // One stray byte or an editor's BOM must not switch off every rule.
    let bytes = std::fs::read(root.join(".shadowignore")).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    text.trim_start_matches('\u{FEFF}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Whether `rel`, or a folder above it, matches a rule. Without a `/` a rule matches
/// at any depth, with one from the root; a trailing `/` matches folders only.
pub fn ignored(rules: &[String], rel: &str, is_dir: bool) -> bool {
    // Workspaces need the rules too, so the file itself is always tracked.
    if rel == ".shadowignore" {
        return false;
    }
    let names: Vec<&str> = rel.split('/').filter(|n| !n.is_empty()).collect();
    rules.iter().any(|rule| {
        let (raw, folders_only) = match rule.strip_suffix('/') {
            Some(raw) => (raw, true),
            None => (rule.as_str(), false),
        };
        let pat = raw.trim_start_matches('/');
        let anchored = raw.contains('/');
        (1..=names.len()).any(|n| {
            let folder = n < names.len() || is_dir;
            let target = if anchored {
                names[..n].join("/")
            } else {
                names[n - 1].to_string()
            };
            (folder || !folders_only) && glob(pat, &target)
        })
    })
}

/// `*` matches a run of characters but not `/`, `?` matches one character.
/// Case is ignored on Windows, as its file names do.
fn glob(pat: &str, text: &str) -> bool {
    let (ps, ts): (Vec<&str>, Vec<&str>) = (pat.split('/').collect(), text.split('/').collect());
    ps.len() == ts.len() && ps.iter().zip(&ts).all(|(p, t)| glob_name(p, t))
}

/// Glob within one name, by backtracking to the last `*` only: no blow-up.
fn glob_name(pat: &str, text: &str) -> bool {
    let fold = |s: &str| -> Vec<char> {
        match cfg!(windows) {
            true => s.chars().map(|c| c.to_ascii_lowercase()).collect(),
            false => s.chars().collect(),
        }
    };
    let (p, t) = (fold(pat), fold(text));
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < t.len() {
        if i < p.len() && (p[i] == '?' || p[i] == t[j]) && p[i] != '*' {
            (i, j) = (i + 1, j + 1);
        } else if i < p.len() && p[i] == '*' {
            (star, mark, i) = (Some(i), j, i + 1);
        } else if let Some(s) = star {
            mark += 1;
            (i, j) = (s + 1, mark);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

/// Whether `rel` lies in a folder below `root` that [`walk`] leaves out, or is
/// named by `<root>/.shadowignore`.
pub fn in_generated(
    root: &Path,
    rules: &[String],
    rel: &str,
    seen: &mut HashMap<PathBuf, bool>,
) -> bool {
    if ignored(rules, rel, false) {
        return true;
    }
    snapshot::rel_path(rel)
        .ancestors()
        .skip(1)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| {
            *seen
                .entry(dir.to_path_buf())
                .or_insert_with(|| is_generated(&root.join(dir)))
        })
}

/// Everything below `root` that belongs to the project, folders before their contents.
pub fn walk(root: &Path) -> impl Iterator<Item = walkdir::Result<walkdir::DirEntry>> + '_ {
    let rules = ignore_rules(root);
    WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |e| {
            let rel = e.path().strip_prefix(root).unwrap_or_else(|_| e.path());
            let is_dir = e.file_type().is_dir();
            !is_reserved(rel)
                && !(is_dir && is_generated(e.path()))
                && !ignored(&rules, &snapshot::rel_name(rel).unwrap_or_default(), is_dir)
        })
}

/// Copy a file, or a symlink as a link, sharing its blocks if the filesystem can.
pub fn clone_entry(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if src.symlink_metadata()?.is_symlink() {
        return fs_utils::make_symlink(&std::fs::read_link(src)?, dst);
    }
    if fs_utils::reflink(src, dst).is_ok() {
        return Ok(());
    }
    fs_utils::copy_file(src, dst)
}

/// Copy the tree below `src` into `base` and `ws`, and describe the copy.
///
/// Each file is read once, so all three agree even if `src` changes meanwhile.
pub fn materialize(src: &Path, base: &Path, ws: &Path) -> Result<Manifest> {
    let mut files = Vec::new();
    for dir in [base, ws] {
        std::fs::create_dir_all(dir)?;
    }
    for entry in walk(src) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src)?;
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(base.join(rel))?;
            std::fs::create_dir_all(ws.join(rel))?;
        } else if entry.file_type().is_file() || entry.file_type().is_symlink() {
            files.push(rel.to_path_buf());
        }
    }
    let entries = files
        .par_iter()
        .map(|rel| {
            let name = snapshot::rel_name(rel)?;
            let found =
                snapshot::copy_entry(&src.join(rel), &name, &base.join(rel), &ws.join(rel))?;
            Ok(found.map(|e| (name, e)))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(entries.into_iter().flatten().collect())
}

/// Link the project's Node packages into the workspace `ws`.
///
/// One link per package: with `node_modules` itself linked, `npm ci` in the workspace
/// would empty the project's.
pub fn link_packages(root: &Path, ws: &Path) -> Result<()> {
    let root = &canonicalize(root)?;
    link_folder(root, ws, &root.join("node_modules"))?;
    for entry in walk(root) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            link_folder(root, ws, &entry.path().join("node_modules"))?;
        }
    }
    Ok(())
}

fn link_folder(root: &Path, ws: &Path, from: &Path) -> Result<()> {
    let to = ws.join(from.strip_prefix(root)?);
    let has_parent = to
        .parent()
        .is_some_and(|p| p.symlink_metadata().is_ok_and(|md| md.is_dir()));
    if !from.is_dir() || !has_parent {
        return Ok(());
    }
    std::fs::create_dir_all(&to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        let is = |prefix: &str| name.to_string_lossy().starts_with(prefix);
        if entry.file_type()?.is_dir() && (is("@") || name == ".bin") {
            link_folder(root, ws, &entry.path())?;
            continue;
        }
        // Skip package manager bookkeeping, caches, and links leading nowhere.
        let Ok(real) = canonicalize(&entry.path()) else {
            continue;
        };
        if is(".") {
            continue;
        }
        // A monorepo's own packages link to its source: use the workspace's version.
        let local = real
            .strip_prefix(root)
            .ok()
            .filter(|rel| !is_reserved(rel))
            .map(|rel| ws.join(rel))
            .filter(|path| path.exists());
        fs_utils::link_package(&local.unwrap_or(real), &to.join(&name))?;
    }
    Ok(())
}

/// Bytes and files that [`materialize`] would copy.
pub fn tree_stats(src: &Path) -> Result<(u64, u64)> {
    let mut bytes = 0u64;
    let mut files = 0u64;
    for entry in walk(src) {
        let entry = entry?;
        if entry.file_type().is_file() {
            files += 1;
            bytes += entry.metadata()?.len();
        }
    }
    Ok((bytes, files))
}

#[cfg(test)]
mod tests;
