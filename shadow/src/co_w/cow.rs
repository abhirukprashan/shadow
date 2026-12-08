// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! Recursive workspace materialisation built on top of the reflink primitives.

use crate::co_w::fs_utils::{self, CowStrategy};
use anyhow::Result;
use std::path::Path;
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
    ".git",
    "node_modules",
];

/// Engine-internal files that live alongside workspace contents and are never
/// treated as tracked content.
pub const RESERVED_FILES: &[&str] = &[".shadow-lock", ".shadow-baseline.json"];

/// Whether any component of `rel` names an engine-internal directory or file.
///
pub fn is_reserved(rel: &Path) -> bool {
    rel.components().any(|c| {
        RESERVED_DIRS.iter().any(|r| c.as_os_str() == *r)
            || RESERVED_FILES.iter().any(|r| c.as_os_str() == *r)
    })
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

/// Whether `rel` lies in a folder below `root` that [`walk`] leaves out.
pub fn in_generated(root: &Path, rel: &str) -> bool {
    Path::new(rel)
        .ancestors()
        .skip(1)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| is_generated(&root.join(dir)))
}

/// Walk everything below `root` that belongs to the project, directories before
/// their contents. Single source of truth for what the engine copies and tracks.
pub fn walk(root: &Path) -> impl Iterator<Item = walkdir::Result<walkdir::DirEntry>> + '_ {
    WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |e| {
            !is_reserved(e.path().strip_prefix(root).unwrap_or(e.path()))
                && !(e.file_type().is_dir() && is_generated(e.path()))
        })
}

/// Copy one file (or the symlink itself), creating parent directories. Falls
/// back to byte copies, for good, the first time a reflink fails.
pub fn clone_entry(src: &Path, dst: &Path, strategy: &mut CowStrategy) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if src.symlink_metadata()?.is_symlink() {
        return fs_utils::make_symlink(&std::fs::read_link(src)?, dst);
    }
    if *strategy == CowStrategy::Reflink {
        if fs_utils::reflink(src, dst).is_ok() {
            return Ok(());
        }
        *strategy = CowStrategy::Copy;
    }
    fs_utils::copy_file(src, dst)
}

/// Materialise `src` into `dst` using CoW reflinks where available, falling
/// back to byte copies. Engine-internal directories are skipped.
///
/// Returns the number of files materialised and the strategy ultimately used.
pub fn materialize(src: &Path, dst: &Path, strategy: CowStrategy) -> Result<(usize, CowStrategy)> {
    materialize_with(src, dst, strategy, |_, _| Ok(()))
}

/// Like [`materialize`], but invokes `on_file(src_path, rel)` for every copied
/// file while the tree is being walked.
///
/// This lets callers (e.g. `Engine::create`) compute a content manifest in the
/// *same* pass as the copy, instead of paying for an extra full tree traversal.
pub fn materialize_with<F>(
    src: &Path,
    dst: &Path,
    strategy: CowStrategy,
    mut on_file: F,
) -> Result<(usize, CowStrategy)>
where
    F: FnMut(&Path, &str) -> Result<()>,
{
    std::fs::create_dir_all(dst)?;
    let mut files = 0usize;
    let mut used = strategy;

    for entry in walk(src) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src)?;
        let target = dst.join(rel);

        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if entry.file_type().is_file() || entry.file_type().is_symlink() {
            clone_entry(entry.path(), &target, &mut used)?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            on_file(entry.path(), &rel_str)?;
            files += 1;
        }
    }

    Ok((files, used))
}

/// Give the workspace `ws` the Node packages installed in the project `root`
/// without copying them.
///
/// Every `node_modules` becomes a real folder with one link per package. Linking
/// the folder itself would be simpler, but then `npm ci` in the workspace empties
/// the project's `node_modules`.
pub fn link_packages(root: &Path, ws: &Path) -> Result<()> {
    if !cfg!(unix) {
        return Ok(());
    }
    let root = &root.canonicalize()?;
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
        let Ok(real) = entry.path().canonicalize() else {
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
        fs_utils::make_symlink(&local.unwrap_or(real), &to.join(&name))?;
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
    fn materialize_copies_tree() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("src/deep")).unwrap();
        std::fs::write(base.path().join("src/root.txt"), b"root").unwrap();
        std::fs::write(base.path().join("src/deep/leaf.txt"), b"leaf").unwrap();

        let out = base.path().join("out");
        let (count, _) = materialize(&base.path().join("src"), &out, CowStrategy::Copy).unwrap();
        assert_eq!(count, 2);
        assert_eq!(std::fs::read(out.join("deep/leaf.txt")).unwrap(), b"leaf");
    }

    #[test]
    fn materialize_skips_reserved_dirs() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(base.path().join("src/.shadow")).unwrap();
        std::fs::write(base.path().join("src/.shadow/db"), b"secret").unwrap();
        std::fs::write(base.path().join("src/keep.txt"), b"keep").unwrap();

        let out = base.path().join("out");
        let (count, _) = materialize(&base.path().join("src"), &out, CowStrategy::Copy).unwrap();
        assert_eq!(count, 1);
        assert!(!out.join(".shadow").exists());
    }

    #[test]
    fn materialize_with_reports_each_file() {
        let base = tempfile::tempdir().unwrap();
        let src = base.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"a").unwrap();
        std::fs::write(src.join("b.txt"), b"b").unwrap();

        let out = base.path().join("out");
        let mut seen = Vec::new();
        let (count, _) = materialize_with(&src, &out, CowStrategy::Copy, |_, rel| {
            seen.push(rel.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 2);
        seen.sort();
        assert_eq!(seen, vec!["a.txt".to_string(), "b.txt".to_string()]);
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
