// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The operation log, and taking operations back.

use super::*;

/// How much history is kept; `revert` works for as many merges as keep their files.
const KEEP_RECORDS: usize = 200;
const KEEP_OPERATIONS: usize = 1000;
const KEEP_EVENTS: u64 = 5000;
const KEEP_MERGE_FILES: usize = 50;

impl Engine {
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
        // Best effort: the operation is done, and the next command tries again.
        let _ = self.forget_old(id);
        Ok(())
    }

    /// Roll back the latest operation and return it.
    pub fn undo(&self) -> Result<OperationLog> {
        // An aborted merge changed nothing.
        let last = self.latest_op(|op| !op.operation.ends_with("-conflict"))?;
        let op = last.context("nothing to undo")?;
        let undo = op.undo.as_ref().context("nothing to undo")?;
        // The workspace it was about: as it is now, and as it was if it may be gone.
        let (now, recorded) = match undo {
            Undo::Create { name, .. } => (Some(self.find(name)?), None),
            Undo::Drop { workspace: w, .. }
            | Undo::Promote { workspace: w, .. }
            | Undo::Sync { workspace: w, .. } => (self.by_id(w.id)?, Some(w.clone())),
            Undo::Commit(c) | Undo::Restore(c) => (self.by_id(c.workspace_id)?, None),
        };
        // Undo would change the files of a task that is in review.
        if let Some(ws) = now.as_ref().filter(|w| w.status == WorkspaceStatus::Active) {
            check_unfrozen(ws)?;
        }
        let ws = now.or(recorded);
        if let Some(ws) = &ws {
            self.check_lead(ws)?;
        }

        match undo {
            Undo::Create { name, merged } => self.undo_create(name, merged.clone())?,
            Undo::Restore(before) => {
                self.restore(&before.id.to_string())?;
            }
            Undo::Drop {
                workspace,
                children,
                commits,
            } => self.undo_drop(op.id, workspace.clone(), children, commits)?,
            Undo::Sync {
                workspace,
                paths,
                baseline,
                after,
            } => {
                self.check_same_since_sync(workspace, paths, after)?;
                self.unsync(op.id, workspace, paths, baseline)?;
            }
            Undo::Promote {
                workspace,
                written,
                deleted,
                commits,
            } => {
                self.unpromote(op.id, &self.locate(workspace.clone()), written, deleted)?;
                self.db.put_commits(commits)?;
                // No longer a merge: `behind` and `revert` skip it.
                self.db.put_operation(&OperationLog {
                    operation: "promotion-undone".into(),
                    undo: None,
                    ..op.clone()
                })?;
            }
            Undo::Commit(commit) => {
                self.db.remove_commits(std::slice::from_ref(commit))?;
                if let Some(ws) = &ws {
                    let _ = fs::remove_dir_all(Self::checkpoint_dir(ws, commit.id));
                }
            }
        }
        let details = format!("undid: {}", op.details.as_deref().unwrap_or_default());
        if let Some(ws) = &ws {
            self.log_event("undone", ws, None, &details);
        }
        // These two were undone by an ordinary operation, which makes the undo undoable too.
        if !matches!(undo, Undo::Create { .. } | Undo::Restore(_)) {
            self.record(Uuid::new_v4(), "undo", details, None)?;
        }
        Ok(op)
    }

    /// Drop the new workspace `name`, unless it has work in it. `merged` is what a merge put there.
    fn undo_create(&self, name: &str, merged: Option<Manifest>) -> Result<()> {
        let ws = self.find(name)?;
        let base = match merged {
            Some(m) => m,
            None => self.baseline(&ws)?,
        };
        let changes = snapshot::diff(&base, &self.workspace_manifest(&ws)?);
        anyhow::ensure!(
            changes.is_empty(),
            "workspace '{name}' has work in it ({} changed); use `shadow drop {name}` to discard them",
            changes.len()
        );
        self.drop(name)
    }

    fn undo_drop(
        &self,
        op: Uuid,
        workspace: Workspace,
        children: &[Uuid],
        commits: &[Commit],
    ) -> Result<()> {
        let workspace = self.locate(workspace);
        self.bring_back(op, &workspace)?;
        self.bring_back_staged(op);
        let mut records = self.list()?;
        records.retain(|w| children.contains(&w.id));
        for child in &mut records {
            child.parent_id = Some(workspace.id);
        }
        records.push(workspace);
        self.db.apply_workspace_changes(&[], &records)?;
        self.db.put_commits(commits)
    }

    /// Undoing a sync puts back the old files, so edits made since would be lost.
    fn check_same_since_sync(
        &self,
        ws: &Workspace,
        paths: &[String],
        after: &Manifest,
    ) -> Result<()> {
        let now = snapshot::entries(Path::new(&self.locate(ws.clone()).path), paths)?;
        let changed: Vec<&str> = paths
            .iter()
            .filter(|rel| now.get(*rel) != after.get(*rel))
            .map(String::as_str)
            .collect();
        anyhow::ensure!(
            changed.is_empty(),
            "{} changed in '{}' since the sync; undo would lose that",
            changed.join(", "),
            ws.name
        );
        Ok(())
    }

    /// The operation whose id starts with `prefix` (the id, or its first characters).
    pub fn operation(&self, prefix: &str) -> Result<OperationLog> {
        let mut found: Vec<OperationLog> = self
            .db
            .operations()?
            .into_iter()
            .filter(|op| op.id.to_string().starts_with(prefix))
            .collect();
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => anyhow::bail!("no operation with id '{prefix}'"),
            _ => anyhow::bail!("'{prefix}' matches more than one operation"),
        }
    }

    /// The newest operation that `wanted` accepts.
    pub fn latest_op(
        &self,
        wanted: impl Fn(&OperationLog) -> bool,
    ) -> Result<Option<OperationLog>> {
        Ok(self.db.operations()?.into_iter().rfind(wanted))
    }

    /// Where operation `op` keeps the files needed to undo it.
    pub fn undo_dir(&self, op: Uuid) -> PathBuf {
        self.root.join(".shadow/undo").join(op.to_string())
    }

    /// Delete the undo data of every operation that can no longer be undone.
    fn forget_old(&self, id: Uuid) -> Result<()> {
        let ops = self.db.operations()?;
        let latest = ops
            .iter()
            .rev()
            .find(|op| !op.operation.ends_with("-conflict"))
            .map(|op| op.id);
        // The newest merges keep their files, so `revert` can take them back.
        let merges: Vec<Uuid> = ops
            .iter()
            .rev()
            .filter(|op| match &op.undo {
                Some(Undo::Promote { .. } | Undo::Sync { .. }) => true,
                Some(Undo::Create { merged, .. }) => merged.is_some(),
                _ => false,
            })
            .take(KEEP_MERGE_FILES)
            .map(|op| op.id)
            .collect();
        // Only the newest operation can be undone with its workspace folder; `revert` needs just `root`.
        for op in merges.iter().filter(|op| Some(**op) != latest) {
            if !self.undo_dir(*op).join(UNFINISHED).exists() {
                let _ = fs::remove_dir_all(self.undo_dir(*op).join("workspace"));
            }
        }
        self.prune(&ops)?;
        self.db.forget_undo(|op| {
            Some(op.id) == latest
                || merges.contains(&op.id)
                || self.undo_dir(op.id).join(UNFINISHED).exists()
        })?;
        let Ok(kept) = fs::read_dir(self.root.join(".shadow/undo")) else {
            return Ok(());
        };
        let live: Vec<PathBuf> = [Some(id), latest]
            .into_iter()
            .flatten()
            .chain(merges)
            .map(|op| self.undo_dir(op))
            .collect();
        for old in kept.flatten().map(|entry| entry.path()) {
            if !live.contains(&old) && !old.join(UNFINISHED).exists() {
                let _ = fs::remove_dir_all(&old);
            }
        }
        Ok(())
    }

    /// Drop the oldest finished records, operations and events beyond the limits above.
    fn prune(&self, ops: &[OperationLog]) -> Result<()> {
        let newest_merge = ops
            .iter()
            .rev()
            .find(|op| op.operation == "promotion-merge")
            .map(|op| op.id);
        let excess = ops.len().saturating_sub(KEEP_OPERATIONS);
        for op in ops.iter().take(excess) {
            if Some(op.id) != newest_merge && !self.undo_dir(op.id).join(UNFINISHED).exists() {
                self.db.remove_operation(&op.id.to_string())?;
            }
        }
        let protected: std::collections::HashSet<Uuid> = ops
            .iter()
            .filter_map(|op| match &op.undo {
                Some(Undo::Promote { workspace, .. }) => Some(workspace.id),
                _ => None,
            })
            .collect();
        let finished: Vec<(Uuid, chrono::DateTime<Utc>)> = self
            .db
            .workspaces()?
            .into_iter()
            .filter(|w| w.status != WorkspaceStatus::Active)
            .map(|w| (w.id, w.state_at.unwrap_or(w.created_at)))
            .collect();
        for id in records_to_drop(&finished, &protected, KEEP_RECORDS) {
            self.db.remove_workspace(&id.to_string())?;
        }
        self.db.prune_events(KEEP_EVENTS)
    }

    /// Apply a staged merge to the project and retire the workspace.
    ///
    /// Its folder is set aside for undo. Its record stays as history, marked merged, and
    /// `find` no longer returns it.
    pub fn promote_staged(
        &self,
        op: Uuid,
        ws: &Workspace,
        staged: &Staged,
        root_seen: &BTreeMap<String, Option<FileEntry>>,
    ) -> Result<Undo> {
        self.check_idle(ws)?;
        staged.check_links(&self.root)?;
        self.keep_for_revert(op, &staged.dir, staged)?;
        staged.check_not_open(&self.root)?;
        // Something saved since the merge read the project would be lost.
        staged.check_unchanged(&self.root, root_seen)?;
        let written = snapshot::entries(&staged.dir, &staged.writes)?;
        // Stored before the first file changes, so that a killed merge can be undone.
        let undo = Undo::Promote {
            workspace: ws.clone(),
            written: written.clone(),
            deleted: staged.deletes.clone(),
            commits: self.commits_of(ws)?,
        };
        let marker = self.undo_dir(op).join(UNFINISHED);
        fs::File::create_new(&marker)?;
        self.db.put_operation(&OperationLog {
            id: op,
            operation: "promotion-merge".into(),
            timestamp: Utc::now(),
            details: Some(format!("merging '{}'", ws.name)),
            undo: Some(undo.clone()),
        })?;

        let applied = self
            .replace_and_retire(op, ws, staged)
            .and_then(|()| Ok(fs::remove_file(&marker)?));
        if let Err(err) = applied {
            if let Err(e) = self.unpromote(op, ws, &written, &staged.deletes) {
                return Err(err.context(format!(
                    "the project is partly merged; the next shadow command tries again to \
                     roll it back ({e:#})"
                )));
            }
            self.db.remove_operation(&op.to_string())?;
            let _ = fs::remove_file(&marker);
            return Err(err);
        }
        self.log_event(
            "merged",
            ws,
            None,
            ws.summary.as_deref().unwrap_or_default(),
        );
        Ok(undo)
    }

    /// Keep the project files that a merge replaces or deletes, and the merged ones from
    /// `dir`, for a later revert to merge against.
    pub fn keep_for_revert(&self, op: Uuid, dir: &Path, staged: &Staged) -> Result<()> {
        let backup = self.undo_dir(op).join("root");
        for rel in staged.paths() {
            if merger::occupied(&self.root, rel) {
                snapshot::copy_path(&self.root, &backup, rel)
                    .with_context(|| format!("backing up '{rel}'"))?;
            }
        }
        let merged = self.undo_dir(op).join("merged");
        fs::create_dir_all(&merged)?;
        for rel in &staged.writes {
            if merger::occupied(dir, rel) {
                snapshot::copy_path(dir, &merged, rel)
                    .with_context(|| format!("saving the merged '{rel}'"))?;
            }
        }
        Ok(())
    }

    /// The part of a merge that changes the project: a failure here is rolled back.
    fn replace_and_retire(&self, op: Uuid, ws: &Workspace, staged: &Staged) -> Result<()> {
        // Windows does not move a folder a program works in: find out before the project
        // is touched.
        if cfg!(windows) {
            self.set_aside(op, ws)?;
            self.bring_back(op, ws)?;
        }
        staged.apply(&self.root)?;
        self.set_aside(op, ws)?;
        // Read again: a check releases the database, so edits made meanwhile must survive.
        let mut merged = self.by_id(ws.id)?.unwrap_or_else(|| ws.clone());
        merged.status = WorkspaceStatus::Merged;
        self.db.put_workspace(&merged)?;
        self.db.remove_commits(&self.commits_of(ws)?)
    }

    /// Undo merge `op`, also one that stopped half way with only some files changed.
    pub(super) fn unpromote(
        &self,
        op: Uuid,
        ws: &Workspace,
        written: &Manifest,
        deleted: &[String],
    ) -> Result<()> {
        let dir = self.undo_dir(op);
        let backup = dir.join("root");
        let mut spare = Staged {
            dir: dir.join("restore"),
            ..Staged::default()
        };
        for rel in written.keys().chain(deleted) {
            let now = merger::current(&self.root, rel)?;
            // A rollback must not stop at a file the merge never got to.
            if now == merger::current(&backup, rel)? {
                continue;
            }
            anyhow::ensure!(
                now.as_ref() == written.get(rel),
                "cannot undo the merge: '{rel}' has been changed since; `shadow revert {}` takes the merge back without undoing later work",
                ws.name
            );
            match merger::occupied(&backup, rel) {
                true => spare.writes.push(rel.clone()),
                false => spare.deletes.push(rel.clone()),
            }
        }
        spare.check_not_open(&self.root)?;
        // `apply` moves files, so work from a copy: the backup must survive an interruption.
        let _ = fs::remove_dir_all(&spare.dir);
        for rel in &spare.writes {
            snapshot::copy_path(&backup, &spare.dir, rel)
                .with_context(|| format!("copying the backup of '{rel}'"))?;
        }
        spare.apply(&self.root)?;
        let aside = dir.join("workspace");
        if ws.internal {
            // A revert's merged copy is internal: undoing the revert discards it.
            let _ = fs::remove_dir_all(aside);
        } else if aside.exists() {
            self.bring_back(op, ws)?;
        }
        self.db.put_workspace(ws)
    }

    /// Keep copies of the workspace files and baseline entries that a sync of `paths` may change.
    pub fn keep_for_sync(&self, op: Uuid, ws: &Workspace, paths: &[String]) -> Result<()> {
        let dir = self.undo_dir(op);
        let base = self.baseline_dir(ws);
        for rel in paths {
            keep_entry(Path::new(&ws.path), &dir.join("ws"), rel)?;
            keep_entry(&base, &dir.join("base"), rel)?;
        }
        Ok(())
    }

    /// Put back what [`Engine::keep_for_sync`] saved and the baseline manifest before the sync.
    pub fn unsync(
        &self,
        op: Uuid,
        ws: &Workspace,
        paths: &[String],
        baseline: &Manifest,
    ) -> Result<()> {
        let ws_dir = PathBuf::from(&self.locate(ws.clone()).path);
        cow::refuse_own_links(&ws_dir)?;
        let dir = self.undo_dir(op);
        for rel in paths {
            put_back(&dir.join("ws"), &ws_dir, rel)?;
            put_back(&dir.join("base"), &ws_dir.join(BASELINE_DIR), rel)?;
        }
        snapshot::write_baseline(&ws_dir, baseline)?;
        let mut current = self
            .by_id(ws.id)?
            .with_context(|| format!("workspace '{}' no longer exists", ws.name))?;
        current.synced_at = ws.synced_at;
        self.db.put_workspace(&current)
    }

    /// Put back the entries of `paths` in the `baseline` from before sync `op` (`revert --sync`).
    pub fn restore_baseline(
        &self,
        op: Uuid,
        ws: &Workspace,
        paths: &[String],
        baseline: &Manifest,
    ) -> Result<()> {
        let ws_dir = PathBuf::from(&self.locate(ws.clone()).path);
        let mut current = snapshot::recorded_baseline(&ws_dir)?;
        for rel in paths {
            put_back(
                &self.undo_dir(op).join("base"),
                &ws_dir.join(BASELINE_DIR),
                rel,
            )?;
            match baseline.get(rel) {
                Some(entry) => current.insert(rel.clone(), entry.clone()),
                None => current.remove(rel),
            };
        }
        snapshot::write_baseline(&ws_dir, &current)
    }

    /// Wait for commands still reading the files, but not forever: one may sit in a pager.
    fn wait_for_readers(&self) -> Result<()> {
        let exclusive = self.reading_file()?;
        for i in 0..300 {
            if !matches!(exclusive.try_lock(), Err(fs::TryLockError::WouldBlock)) {
                break;
            }
            if i == 20 {
                eprintln!("waiting for a `shadow status` or `shadow diff` to finish");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok(())
    }

    /// Move a workspace's directory out of the way instead of deleting it.
    pub(super) fn set_aside(&self, op: Uuid, ws: &Workspace) -> Result<()> {
        let dir = self.undo_dir(op);
        fs::create_dir_all(&dir)?;
        if Path::new(&ws.path).exists() {
            self.wait_for_readers()?;
            retry_busy(|| fs::rename(&ws.path, dir.join("workspace"))).with_context(|| {
                let queued = self.root.join(".shadow/merge-queue.json").exists();
                let hint = match (cfg!(windows), queued) {
                    (false, _) => "",
                    (true, true) => {
                        "; it is in use: close the program using it, then run `shadow merge --continue`"
                    }
                    (true, false) => {
                        "; it is in use: close the program using it, then run the merge again"
                    }
                };
                format!("removing workspace directory {}{hint}", ws.path)
            })?;
        }
        Ok(())
    }

    /// Keep the staged merges of `name` with drop `op`. Best effort.
    pub(super) fn set_aside_staged(&self, op: Uuid, name: &str) {
        let dir = self.undo_dir(op);
        let conflicts = self.root.join(".shadow/conflicts");
        let mine = |key: &str| key.split('+').any(|part| part == name);
        let from = [
            (&self.staging_dir, dir.join("staging"), ""),
            (&conflicts, dir.join("conflicts"), ".json"),
        ];
        for (src, to, suffix) in from {
            let Ok(entries) = fs::read_dir(src) else {
                continue;
            };
            for entry in entries.flatten() {
                let file = entry.file_name().to_string_lossy().into_owned();
                if mine(file.strip_suffix(suffix).unwrap_or(&file)) {
                    let _ = fs::create_dir_all(&to);
                    let _ = fs::rename(entry.path(), to.join(&file));
                }
            }
        }
    }

    /// Put back the staged merge files that drop `op` set aside. Best effort.
    fn bring_back_staged(&self, op: Uuid) {
        let dir = self.undo_dir(op);
        move_entries(&dir.join("staging"), &self.staging_dir);
        move_entries(&dir.join("conflicts"), &self.root.join(".shadow/conflicts"));
    }

    fn bring_back(&self, op: Uuid, ws: &Workspace) -> Result<()> {
        retry_busy(|| fs::rename(self.undo_dir(op).join("workspace"), &ws.path))
            .with_context(|| format!("bringing back workspace '{}'", ws.name))
    }
}

/// The records to delete to leave at most `keep`: oldest first, never a `protected` one.
pub(super) fn records_to_drop(
    finished: &[(Uuid, chrono::DateTime<Utc>)],
    protected: &std::collections::HashSet<Uuid>,
    keep: usize,
) -> Vec<Uuid> {
    let mut by_time = finished.to_vec();
    by_time.sort_by_key(|(_, at)| *at);
    let excess = finished.len().saturating_sub(keep);
    by_time
        .into_iter()
        .filter(|(id, _)| !protected.contains(id))
        .take(excess)
        .map(|(id, _)| id)
        .collect()
}

/// Copy `dir/rel` into `saved/rel` when it exists.
pub(super) fn keep_entry(dir: &Path, saved: &Path, rel: &str) -> Result<()> {
    let src = dir.join(snapshot::rel_path(rel));
    // A folder or link in the way is never changed by a sync, so there is nothing to keep.
    if snapshot::blocking_parent(dir, rel).is_none()
        && src.symlink_metadata().is_ok_and(|m| !m.is_dir())
    {
        snapshot::copy_path(dir, saved, rel)?;
    }
    Ok(())
}

/// Make `dir/rel` the copy kept in `saved/rel`, or remove it when none was kept.
fn put_back(saved: &Path, dir: &Path, rel: &str) -> Result<()> {
    if snapshot::blocking_parent(dir, rel).is_some() {
        return Ok(());
    }
    let dst = dir.join(snapshot::rel_path(rel));
    match dst.symlink_metadata() {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => fs::remove_file(&dst)?,
        Err(_) => {}
    }
    let kept = saved.join(snapshot::rel_path(rel));
    if kept.symlink_metadata().is_ok() {
        snapshot::copy_path(saved, dir, rel)?;
    }
    Ok(())
}

/// Move every entry of `from` into `to`. Best effort: a missing folder is fine.
fn move_entries(from: &Path, to: &Path) {
    let (false, Ok(entries)) = (from.is_symlink(), fs::read_dir(from)) else {
        return;
    };
    let _ = fs::create_dir_all(to);
    for entry in entries.flatten() {
        let _ = fs::rename(entry.path(), to.join(entry.file_name()));
    }
}
