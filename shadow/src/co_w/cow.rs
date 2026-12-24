// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Recursive workspace materialisation built on top of the reflink primitives.

use crate::co_w::fs_utils;
use crate::engine::snapshot::{self, Manifest};
use crate::utils::fs::canonicalize;
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Internal directories that must never be copied into a workspace. This
/// includes engine state (which would recurse) and per-workspace build
/// artifacts (`node_modules/`, `.shadow-artifacts/`) which are isolated per
/// workspace rather than shared. Folders that need a closer look are
/// handled by [`is_generated`].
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

/// Engine-internal files that live alongside workspace contents and are never
/// treated as tracked content.
pub const RESERVED_FILES: &[&str] = &[
    ".shadow-lock",
    ".shadow-baseline.json",
    ".shadow-sync-conflicts.json",
];

/// Whether any component of `rel` names an engine-internal directory or file.
///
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
                && plain.starts_with(&stem[..2])
                && stem[2..].bytes().all(|b| b.is_ascii_hexdigit()))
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

/// Whether `dir` holds installed dependencies, caches or build output, which
/// are large, easy to recreate, and never copied, tracked or merged.
///
/// Names that projects also use for source code (`dist`, `build`, `vendor`) are
/// left alone, and `target` only counts next to a build file that produces it.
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

/// Whether the `/`-separated `rel`, or a folder above it, matches a rule. A rule
/// without a `/` matches a name at any depth, one with a `/` matches from the
/// root, and a trailing `/` matches folders only.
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

/// Walk everything below `root` that belongs to the project, directories before
/// their contents. Single source of truth for what the engine copies and tracks.
pub fn walk(root: &Path) -> impl Iterator<Item = walkdir::Result<walkdir::DirEntry>> + '_ {
    let rules = ignore_rules(root);
    WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |e| {
            let rel = e.path().strip_prefix(root).unwrap_or(e.path());
            let is_dir = e.file_type().is_dir();
            !is_reserved(rel)
                && !(is_dir && is_generated(e.path()))
                && !ignored(&rules, &snapshot::rel_name(rel).unwrap_or_default(), is_dir)
        })
}

/// Copy one file (or the symlink itself), creating parent directories. A
/// failed reflink falls back to a byte copy.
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

/// Copy the tree below `src` into `base` and `ws`, skipping engine-internal and
/// generated directories, and describe what was copied.
///
/// Directories are made first, then files are copied in parallel, each read
/// once, so the manifest, `base` and `ws` agree even if `src` changes meanwhile.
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

/// Give the workspace `ws` the Node packages installed in the project `root`
/// without copying them.
///
/// Every `node_modules` becomes a real folder with one link per package. Linking
/// the folder itself would be simpler, but then `npm ci` in the workspace empties
/// the project's `node_modules`.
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
        // A monorepo's own packages are links to its source: use the
        // workspace's version of that, not the project's.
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

/// Aggregate size of the tree [`materialize`] would copy.
///
/// Uses the exact same reserved-directory pruning as the copy walk, so the
/// numbers describe the real clone cost: engine state, `.git`, `target/`,
/// `node_modules/` etc. never count because they are never copied. Returns
/// `(bytes, files)`.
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
mod tests {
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
}

#[cfg(test)]
mod ignore_tests {
    use super::*;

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
}
