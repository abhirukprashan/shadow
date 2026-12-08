// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! The central workspace engine.
//!
//! [`Engine`] ties together the CoW primitives, the `redb` metadata store, the
//! heartbeat liveness tracker and the manifest-based snapshotting. It is the
//! single entry point used by the CLI.

use crate::co_w::cow;
use crate::co_w::fs_utils::CowStrategy;
use crate::engine::heartbeat::Heartbeat;
use crate::engine::snapshot::{self, Manifest};
use crate::merger::merger;
use crate::storage::db::Db;
use crate::storage::models::{Commit, OperationLog, Undo, Workspace, WorkspaceStatus};
use anyhow::{Context, Result};
use chrono::Utc;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Name of the sidecar file holding a workspace's baseline manifest.
pub const BASELINE_FILE: &str = ".shadow-baseline.json";

/// Directory inside a workspace holding a reflinked copy of the pristine base
/// tree, used as the merge base for line-level three-way merging.
pub const BASELINE_DIR: &str = ".shadow-baseline";

/// Directory inside a workspace holding its checkpoints, so that they come and
/// go with the workspace. Each has a `manifest.json` describing the whole tree,
/// and under `files/` only what differs from the baseline.
const CHECKPOINTS_DIR: &str = ".shadow-checkpoints";

/// Root-relative locations owned by the engine.
#[derive(Clone)]
pub struct Engine {
    root: PathBuf,
    workspaces_dir: PathBuf,
    staging_dir: PathBuf,
    db_path: PathBuf,
    fs_name: String,
    strategy: CowStrategy,
    db: Db,
}

impl Engine {
    /// Open the engine rooted at `root`, creating engine directories and the
    /// metadata store if they do not yet exist.
    pub fn open(root: &Path) -> Result<Self> {
        let workspaces_dir = root.join(".shadow-workspaces");
        let staging_dir = root.join(".shadow/staging");
        let db_path = root.join(".shadow/metadata.redb");

        // Creating the staging dir also creates its `.shadow` parent.
        fs::create_dir_all(&workspaces_dir)?;
        fs::create_dir_all(&staging_dir)?;

        // One statfs serves both the strategy probe and diagnostics.
        let fs_name = crate::utils::fs::detect_fs_name(root);
        let strategy = CowStrategy::for_fs(&fs_name);
        let db = Db::open(&db_path)?;

        Ok(Self {
            root: root.to_path_buf(),
            workspaces_dir,
            staging_dir,
            db_path,
            fs_name,
            strategy,
            db,
        })
    }

    /// Find the project root for `start` by walking up its ancestors looking
    /// for an existing engine layout (`.shadow/metadata.redb`).
    ///
    /// This lets commands such as `shadow commit` work from inside a workspace
    /// directory, where the current directory is not itself the project root.
    pub fn discover(start: &Path) -> Option<PathBuf> {
        let start = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
        for ancestor in start.ancestors() {
            if ancestor.join(".shadow/metadata.redb").exists() || ancestor.join(".shadow").is_dir()
            {
                return Some(ancestor.to_path_buf());
            }
        }
        None
    }

    /// Open the engine for `start`, using [`Engine::discover`] to locate the
    /// project root, or `start` itself when no existing engine is found.
    pub fn open_discovered(start: &Path) -> Result<Self> {
        let root = Self::discover(start).unwrap_or_else(|| start.to_path_buf());
        Self::open(&root)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Path to the machine-readable conflict manifest.
    pub fn conflicts_json_path(&self) -> PathBuf {
        self.root.join(".shadow/conflicts.json")
    }

    /// Directory holding the user's saved edits to conflicted files.
    pub fn resolutions_dir(&self) -> PathBuf {
        self.root.join(".shadow/resolved")
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Canonical directory name for a workspace (`<name>_<uuid>`).
    fn dir_name(name: &str, id: Uuid) -> String {
        format!("{name}_{id}")
    }

    /// Create a new CoW workspace, optionally stacked on `parent`.
    ///
    /// The base tree (the parent workspace, or the project root when `parent`
    /// is `None`) is materialised via reflinks *and hashed in the same walk*,
    /// so the baseline manifest costs no extra tree traversal.
    pub fn create(&self, name: &str, parent: Option<&str>) -> Result<Workspace> {
        validate_workspace_name(name)?;
        if self.find(name).is_ok() {
            anyhow::bail!("workspace '{name}' already exists");
        }

        let (base_dir, parent_id) = match parent {
            Some(p) => {
                let parent_ws = self.find(p)?;
                (PathBuf::from(&parent_ws.path), Some(parent_ws.id))
            }
            None => (self.root.clone(), None),
        };

        let id = Uuid::new_v4();
        let ws_path = self.workspaces_dir.join(Self::dir_name(name, id));
        fs::create_dir_all(&ws_path)?;

        // Materialise the base tree into the workspace while computing the
        // baseline manifest in the same pass (seed `.shadow` dirs are absent
        // from the base, so nothing reserved is copied).
        let mut base_manifest = Manifest::new();
        cow::materialize_with(&base_dir, &ws_path, self.strategy, |src_file, rel| {
            if let Some(entry) = snapshot::entry(src_file, rel)? {
                base_manifest.insert(rel.to_string(), entry);
            }
            Ok(())
        })
        .with_context(|| format!("materialising workspace '{name}' from base"))?;

        // Also keep a reflinked copy of the pristine base tree inside the
        // workspace. This is the merge *base* used for line-level diff3
        // merging; reflinks make it effectively free on CoW filesystems.
        let base_snapshot = ws_path.join(BASELINE_DIR);
        cow::materialize(&base_dir, &base_snapshot, self.strategy)
            .with_context(|| format!("recording merge base for '{name}'"))?;

        // Always the project's packages, even for a stacked workspace: links to
        // a parent's would break once the parent is merged or dropped.
        cow::link_packages(&self.root, &ws_path)
            .with_context(|| format!("linking installed packages into '{name}'"))?;

        fs::write(
            ws_path.join(BASELINE_FILE),
            serde_json::to_vec(&base_manifest)?,
        )?;

        let hb = Heartbeat::new(&ws_path);
        hb.write()?;

        let now = Utc::now();
        let ws = Workspace {
            id,
            name: name.to_string(),
            parent_id,
            path: ws_path.to_string_lossy().to_string(),
            created_at: now,
            status: WorkspaceStatus::Active,
            last_heartbeat: now,
        };
        self.db.put_workspace(&ws)?;

        let undo = Undo::Create {
            name: name.to_string(),
        };
        self.record(
            Uuid::new_v4(),
            "new",
            format!("created workspace '{name}'"),
            Some(undo),
        )?;

        Ok(ws)
    }

    /// All known workspaces, oldest first.
    pub fn list(&self) -> Result<Vec<Workspace>> {
        self.db.workspaces()
    }

    pub fn find(&self, name: &str) -> Result<Workspace> {
        // Every name-based command lands here, so checking up front covers
        // them all in one place.
        validate_workspace_name(name)?;
        let all = self.db.workspaces()?;
        all.into_iter()
            .filter(|w| w.name == name && w.status == WorkspaceStatus::Active)
            .max_by_key(|w| w.created_at)
            .ok_or_else(|| anyhow::anyhow!("workspace '{name}' not found"))
    }

    pub fn touch(&self, name: &str) -> Result<()> {
        let ws = self.find(name)?;
        self.touch_workspace(&ws)
    }

    /// Refresh a workspace's heartbeat (avoids a second DB lookup when the
    /// caller already resolved the record).
    pub fn touch_workspace(&self, ws: &Workspace) -> Result<()> {
        Heartbeat::new(Path::new(&ws.path)).write()
    }

    pub fn is_alive(&self, ws: &Workspace) -> bool {
        Heartbeat::new(Path::new(&ws.path)).is_alive()
    }

    /// Load the baseline manifest recorded at creation time.
    ///
    /// Leaves out folders that are no longer tracked in the workspace, or their
    /// files would look deleted and a merge would delete them from the project.
    pub fn baseline(&self, ws: &Workspace) -> Result<Manifest> {
        let path = Path::new(&ws.path).join(BASELINE_FILE);
        let raw = fs::read(&path)
            .with_context(|| format!("missing baseline manifest for '{}'", ws.name))?;
        let mut manifest: Manifest = serde_json::from_slice(&raw)?;
        manifest.retain(|rel, _| !cow::in_generated(Path::new(&ws.path), rel));
        Ok(manifest)
    }

    /// Directory holding the workspace's pristine base tree (merge base).
    pub fn baseline_dir(&self, ws: &Workspace) -> PathBuf {
        Path::new(&ws.path).join(BASELINE_DIR)
    }

    /// Empty and recreate the staging directory, returning its path.
    pub fn reset_staging(&self) -> Result<PathBuf> {
        if self.staging_dir.exists() {
            fs::remove_dir_all(&self.staging_dir)?;
        }
        fs::create_dir_all(&self.staging_dir)?;
        Ok(self.staging_dir.clone())
    }

    /// Load the current (live) manifest of a workspace's tracked files.
    pub fn workspace_manifest(&self, ws: &Workspace) -> Result<Manifest> {
        snapshot::compute(Path::new(&ws.path))
    }

    /// The project root's current manifest ("theirs").
    pub fn root_manifest(&self) -> Result<Manifest> {
        snapshot::compute(&self.root)
    }

    /// Save a checkpoint of the workspace whose directory contains `cwd`.
    pub fn commit(&self, cwd: &Path, message: &str) -> Result<Commit> {
        let (commit, _) = self.checkpoint(&self.find_by_path(cwd)?, message)?;
        self.record(
            Uuid::new_v4(),
            "commit",
            format!("saved checkpoint '{message}'"),
            Some(Undo::Commit(commit.clone())),
        )?;
        Ok(commit)
    }

    fn checkpoint_dir(ws: &Workspace, id: Uuid) -> PathBuf {
        Path::new(&ws.path)
            .join(CHECKPOINTS_DIR)
            .join(id.to_string())
    }

    /// Save the workspace's current files, returning them as a manifest too.
    fn checkpoint(&self, ws: &Workspace, message: &str) -> Result<(Commit, Manifest)> {
        let commit = Commit {
            id: Uuid::new_v4(),
            workspace_id: ws.id,
            message: message.to_string(),
            timestamp: Utc::now(),
        };
        let dir = Self::checkpoint_dir(ws, commit.id);
        fs::create_dir_all(&dir)?;

        let base = self.baseline(ws)?;
        let mut manifest = self.workspace_manifest(ws)?;
        let mut strategy = self.strategy;
        for (rel, entry) in &mut manifest {
            if base.get(rel) == Some(entry) {
                continue;
            }
            let saved = dir.join("files").join(rel);
            cow::clone_entry(&Path::new(&ws.path).join(rel), &saved, &mut strategy)
                .with_context(|| format!("saving '{rel}'"))?;
            // Describe the copy: the original may have changed since the walk.
            *entry = snapshot::entry(&saved, rel)?
                .with_context(|| format!("'{rel}' changed while it was being saved"))?;
        }
        fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
        self.db.put_commit(&commit)?;
        Ok((commit, manifest))
    }

    /// Put a workspace's files back to the checkpoint whose id starts with
    /// `prefix`. The current files are checkpointed first, so nothing is lost.
    pub fn restore(&self, prefix: &str) -> Result<Commit> {
        let mut found = self.db.commits()?;
        found.retain(|c| c.id.to_string().starts_with(prefix));
        let commit = match found.as_slice() {
            [one] => one.clone(),
            [] => anyhow::bail!("no checkpoint '{prefix}'; see `shadow log`"),
            _ => anyhow::bail!("checkpoint '{prefix}' is ambiguous; use more characters"),
        };
        let short = &commit.id.to_string()[..8];
        let ws = self
            .db
            .workspaces()?
            .into_iter()
            .find(|w| w.id == commit.workspace_id && w.status == WorkspaceStatus::Active)
            .with_context(|| format!("the workspace of checkpoint {short} no longer exists"))?;
        let dir = Self::checkpoint_dir(&ws, commit.id);
        let raw = fs::read(dir.join("manifest.json")).with_context(|| {
            format!("checkpoint {short} has no saved files (made by an older version?)")
        })?;
        let wanted: Manifest = serde_json::from_slice(&raw)?;

        let (before, current) = self.checkpoint(&ws, &format!("before restoring {short}"))?;
        let (mut writes, mut deletes) = (Vec::new(), Vec::new());
        for change in snapshot::diff(&current, &wanted) {
            match change.kind {
                snapshot::ChangeKind::Deleted => deletes.push(change.path),
                _ => writes.push(change.path),
            }
        }

        let ws_path = Path::new(&ws.path);
        merger::check(ws_path, &writes, &deletes)?;
        let base = self.baseline(&ws)?;
        let op = Uuid::new_v4();
        let staged = self.undo_dir(op).join("restore");
        let mut strategy = self.strategy;
        for rel in &writes {
            let source = if base.get(rel) == wanted.get(rel) {
                self.baseline_dir(&ws)
            } else {
                dir.join("files")
            };
            cow::clone_entry(&source.join(rel), &staged.join(rel), &mut strategy)
                .with_context(|| format!("restoring '{rel}'"))?;
        }
        merger::apply(&staged, ws_path, &writes, &deletes)?;
        self.record(
            op,
            "restore",
            format!("restored '{}' to checkpoint {short}", ws.name),
            Some(Undo::Restore(before)),
        )?;
        Ok(commit)
    }

    /// Internal checkpoints across all workspaces, oldest first.
    pub fn commits(&self) -> Result<Vec<Commit>> {
        self.db.commits()
    }

    /// Resolve the workspace that contains `path`, if any.
    pub fn find_by_path(&self, path: &Path) -> Result<Workspace> {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let all = self.db.workspaces()?;
        all.into_iter()
            .filter(|w| {
                let ws_path = Path::new(&w.path)
                    .canonicalize()
                    .unwrap_or_else(|_| PathBuf::from(&w.path));
                canonical.starts_with(&ws_path)
            })
            .max_by_key(|w| Path::new(&w.path).components().count())
            .ok_or_else(|| anyhow::anyhow!("not inside a tracked workspace"))
    }

    /// Drop a workspace: detach any children, set the directory aside and remove
    /// the metadata.
    ///
    /// Reflink-based children hold independent references to their data, so
    /// deleting a parent never corrupts a child; children are simply detached
    /// from the dropped parent. All metadata mutations happen in one atomic
    /// transaction.
    pub fn drop(&self, name: &str) -> Result<()> {
        let ws = self.find(name)?;

        // Detach children (CoW refcounts stay valid; lineage just changes).
        let detached: Vec<Workspace> = self
            .db
            .workspaces()?
            .into_iter()
            .filter(|w| w.parent_id == Some(ws.id))
            .map(|mut child| {
                child.parent_id = None;
                child
            })
            .collect();

        let op = Uuid::new_v4();
        self.set_aside(op, &ws)?;
        self.db
            .apply_workspace_changes(&[ws.id.to_string()], &detached)?;
        let undo = Undo::Drop {
            workspace: ws,
            children: detached.iter().map(|c| c.id).collect(),
        };
        self.record(
            op,
            "drop",
            format!("dropped workspace '{name}'"),
            Some(undo),
        )
    }

    /// Where operation `op` keeps the files needed to undo it.
    fn undo_dir(&self, op: Uuid) -> PathBuf {
        self.root.join(".shadow/undo").join(op.to_string())
    }

    /// Move a workspace's directory out of the way instead of deleting it.
    fn set_aside(&self, op: Uuid, ws: &Workspace) -> Result<()> {
        let dir = self.undo_dir(op);
        fs::create_dir_all(&dir)?;
        if Path::new(&ws.path).exists() {
            fs::rename(&ws.path, dir.join("workspace"))
                .with_context(|| format!("removing workspace directory {}", ws.path))?;
        }
        Ok(())
    }

    fn bring_back(&self, op: Uuid, ws: &Workspace) -> Result<()> {
        fs::rename(self.undo_dir(op).join("workspace"), &ws.path)
            .with_context(|| format!("bringing back workspace '{}'", ws.name))
    }

    /// Log an operation. Only the latest one can be undone, so the files kept
    /// for earlier ones are deleted here.
    pub fn record(
        &self,
        id: Uuid,
        operation: &str,
        details: String,
        undo: Option<Undo>,
    ) -> Result<()> {
        self.db.put_operation(&OperationLog {
            id,
            operation: operation.to_string(),
            timestamp: Utc::now(),
            details: Some(details),
            undo,
        })?;
        let Ok(kept) = fs::read_dir(self.root.join(".shadow/undo")) else {
            return Ok(());
        };
        for old in kept {
            let old = old?.path();
            if old != self.undo_dir(id) {
                fs::remove_dir_all(&old)
                    .with_context(|| format!("cleaning up {}", old.display()))?;
            }
        }
        Ok(())
    }

    /// Roll back the latest operation and return it.
    pub fn undo(&self) -> Result<OperationLog> {
        let last = self
            .db
            .operations()?
            .into_iter()
            // An aborted merge changed nothing.
            .rfind(|op| !op.operation.ends_with("-conflict"));
        let Some((op, undo)) = last.and_then(|op| op.undo.clone().map(|undo| (op, undo))) else {
            anyhow::bail!("nothing to undo");
        };
        match undo {
            // These are ordinary operations, which makes the undo undoable too.
            Undo::Create { name } => {
                self.drop(&name)?;
                return Ok(op);
            }
            Undo::Restore(before) => {
                self.restore(&before.id.to_string())?;
                return Ok(op);
            }
            Undo::Drop {
                workspace,
                children,
            } => {
                self.bring_back(op.id, &workspace)?;
                let mut records = self.db.workspaces()?;
                records.retain(|w| children.contains(&w.id));
                for child in &mut records {
                    child.parent_id = Some(workspace.id);
                }
                records.push(workspace);
                self.db.apply_workspace_changes(&[], &records)?;
            }
            Undo::Promote {
                workspace,
                written,
                deleted,
            } => {
                for rel in written.keys().chain(&deleted) {
                    let now = snapshot::entry(&self.root.join(rel), rel)?;
                    if now.as_ref() != written.get(rel) {
                        anyhow::bail!("cannot undo the merge: '{rel}' has been changed since");
                    }
                }
                let backup = self.undo_dir(op.id).join("root");
                let (restore, remove): (Vec<String>, Vec<String>) = written
                    .into_keys()
                    .chain(deleted)
                    .partition(|rel| merger::occupied(&backup, rel));
                merger::apply(&backup, &self.root, &restore, &remove)?;
                self.bring_back(op.id, &workspace)?;
                self.db.put_workspace(&workspace)?;
            }
            Undo::Commit(commit) => {
                self.db.remove_commit(&commit.id.to_string())?;
                let all = self.db.workspaces()?;
                if let Some(ws) = all.iter().find(|w| w.id == commit.workspace_id) {
                    let _ = fs::remove_dir_all(Self::checkpoint_dir(ws, commit.id));
                }
            }
        }
        let details = format!("undid: {}", op.details.as_deref().unwrap_or_default());
        self.record(Uuid::new_v4(), "undo", details, None)?;
        Ok(op)
    }

    /// Reconcile metadata against the physical workspace directory.
    pub fn reconcile(&self) -> Result<crate::engine::reconciler::ReconcileReport> {
        crate::engine::reconciler::reconcile(&self.db, &self.workspaces_dir)
    }

    /// Apply staged merge results to the project root and retire the workspace.
    ///
    /// The directory is set aside but the metadata record stays, flagged
    /// `Merged`, so `shadow status` can keep reporting the workspace as a
    /// consumed member of the project history. The record survives
    /// reconciliation and `find` no longer resolves it, so a merged name is
    /// inert for checkout/exec/merge while still being visible as history.
    pub fn promote_staged(
        &self,
        op: Uuid,
        ws: &Workspace,
        writes: &[String],
        deletes: &[String],
    ) -> Result<Undo> {
        let backup = self.undo_dir(op).join("root");
        let mut strategy = self.strategy;
        for rel in writes.iter().chain(deletes) {
            if merger::occupied(&self.root, rel) {
                cow::clone_entry(&self.root.join(rel), &backup.join(rel), &mut strategy)
                    .with_context(|| format!("backing up '{rel}'"))?;
            }
        }
        merger::apply(&self.staging_dir, &self.root, writes, deletes)?;

        let mut written = Manifest::new();
        for rel in writes {
            if let Some(entry) = snapshot::entry(&self.root.join(rel), rel)? {
                written.insert(rel.clone(), entry);
            }
        }
        self.set_aside(op, ws)?;
        let mut merged = ws.clone();
        merged.status = WorkspaceStatus::Merged;
        self.db.put_workspace(&merged)?;
        Ok(Undo::Promote {
            workspace: ws.clone(),
            written,
            deleted: deletes.to_vec(),
        })
    }

    /// The filesystem name for this project's root (cached at open).
    pub fn fs_name(&self) -> &str {
        &self.fs_name
    }
}

/// Workspace names become directory names and DB keys, so a name like
/// `../x` or `/abs` has to be rejected before it reaches the filesystem.
pub fn validate_workspace_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        anyhow::bail!(
            "invalid workspace name '{name}': use 1-64 characters \
             [A-Za-z0-9._-] starting with a letter or digit (no path \
             separators, '..', or leading dots)"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_workspace_name;

    #[test]
    fn accepts_reasonable_names() {
        for name in ["dev", "feature-auth", "a", "A1", "x_y.z-1", "0ab"] {
            assert!(
                validate_workspace_name(name).is_ok(),
                "should accept {name}"
            );
        }
    }

    #[test]
    fn rejects_traversal_and_separators() {
        for name in [
            "",
            "..",
            ".",
            "../evil",
            "../../../../tmp/evil",
            "a/b",
            "/abs",
            ".hidden",
            "-flag",
            "_x",
            "a..b/..",
            &"x".repeat(65),
            "with space",
            "with\nnewline",
        ] {
            assert!(
                validate_workspace_name(name).is_err(),
                "should reject {name:?}"
            );
        }
    }
}
