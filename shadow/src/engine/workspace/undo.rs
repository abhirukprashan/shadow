// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The operation log, and taking operations back.

use super::*;

/// How much history is kept: finished records, operations, events, and merges whose files stay for `revert`.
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
        let last = self
            .db
            .operations()?
            .into_iter()
            // An aborted merge changed nothing.
            .rfind(|op| !op.operation.ends_with("-conflict"));
        let Some((op, undo)) = last.and_then(|op| op.undo.clone().map(|undo| (op, undo))) else {
            anyhow::bail!("nothing to undo");
        };
        // Undo would change the files of a task that is in review.
        let current = match &undo {
            Undo::Create { name, .. } => self.find(name).ok(),
            Undo::Drop { workspace: w, .. }
            | Undo::Promote { workspace: w, .. }
            | Undo::Sync { workspace: w, .. } => self.list()?.into_iter().find(|x| x.id == w.id),
            Undo::Commit(c) | Undo::Restore(c) => {
                self.list()?.into_iter().find(|x| x.id == c.workspace_id)
            }
        };
        if let Some(ws) = current
            .as_ref()
            .filter(|w| w.status == WorkspaceStatus::Active)
        {
            check_unfrozen(ws)?;
        }
        // The task the undone operation was about, even one it has since dropped.
        let named = match &undo {
            Undo::Drop { workspace: w, .. }
            | Undo::Promote { workspace: w, .. }
            | Undo::Sync { workspace: w, .. } => Some(current.clone().unwrap_or_else(|| w.clone())),
            Undo::Create { name, .. } => Some(self.find(name)?),
            _ => current.clone(),
        };
        if let Some(ws) = &named {
            self.check_lead(ws)?;
        }
        let details = format!("undid: {}", op.details.as_deref().unwrap_or_default());
        match undo {
            // These are ordinary operations, which makes the undo undoable too.
            Undo::Create { name, merged } => {
                let ws = self.find(&name)?;
                let base = match merged {
                    Some(m) => m,
                    None => self.baseline(&ws)?,
                };
                let changes = snapshot::diff(&base, &self.workspace_manifest(&ws)?);
                if !changes.is_empty() {
                    anyhow::bail!(
                        "workspace '{name}' has work in it ({} changed); use `shadow drop {name}` to discard them",
                        changes.len()
                    );
                }
                self.drop(&name)?;
                self.log_event("undone", &ws, None, &details);
                return Ok(op);
            }
            Undo::Restore(before) => {
                self.restore(&before.id.to_string())?;
                if let Some(ws) = &named {
                    self.log_event("undone", ws, None, &details);
                }
                return Ok(op);
            }
            Undo::Drop {
                workspace,
                children,
                commits,
            } => {
                let workspace = self.locate(workspace);
                self.bring_back(op.id, &workspace)?;
                self.bring_back_staged(op.id);
                let mut records = self.list()?;
                records.retain(|w| children.contains(&w.id));
                for child in &mut records {
                    child.parent_id = Some(workspace.id);
                }
                records.push(workspace);
                self.db.apply_workspace_changes(&[], &records)?;
                for c in &commits {
                    self.db.put_commit(c)?;
                }
            }
            Undo::Sync {
                workspace,
                paths,
                baseline,
                after,
            } => {
                // Undo puts back the old files, so edits made since would be lost.
                let dir = PathBuf::from(&self.locate(workspace.clone()).path);
                let mut changed = Vec::new();
                for rel in &paths {
                    let now = snapshot::entry(&dir.join(snapshot::rel_path(rel)), rel)?;
                    if now.as_ref() != after.get(rel) {
                        changed.push(rel.clone());
                    }
                }
                if !changed.is_empty() {
                    anyhow::bail!(
                        "{} changed in '{}' since the sync; undo would lose that",
                        changed.join(", "),
                        workspace.name
                    );
                }
                self.unsync(op.id, &workspace, &paths, &baseline)?;
            }
            Undo::Promote {
                workspace,
                written,
                deleted,
                commits,
            } => {
                self.unpromote(op.id, &self.locate(workspace), &written, &deleted)?;
                for c in &commits {
                    self.db.put_commit(c)?;
                }
            }
            Undo::Commit(commit) => {
                self.db.remove_commit(&commit.id.to_string())?;
                let all = self.list()?;
                if let Some(ws) = all.iter().find(|w| w.id == commit.workspace_id) {
                    let _ = fs::remove_dir_all(Self::checkpoint_dir(ws, commit.id));
                }
            }
        }
        // An undone merge is no longer a merge: `behind` and `revert` skip it.
        if matches!(op.undo, Some(Undo::Promote { .. })) {
            let undone = OperationLog {
                operation: "promotion-undone".into(),
                undo: None,
                ..op.clone()
            };
            self.db.put_operation(&undone)?;
        }
        if let Some(ws) = &named {
            self.log_event("undone", ws, None, &details);
        }
        self.record(Uuid::new_v4(), "undo", details, None)?;
        Ok(op)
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

    /// What `pick` makes of the newest operation it accepts.
    fn latest_op<T>(&self, pick: impl Fn(OperationLog) -> Option<T>) -> Result<Option<T>> {
        Ok(self.db.operations()?.into_iter().rev().find_map(pick))
    }

    /// The newest sync of `ws`: its operation id and the synced paths.
    pub fn latest_sync_of(&self, ws: &Workspace) -> Result<(Uuid, Vec<String>)> {
        self.latest_op(|op| match op.undo {
            Some(Undo::Sync {
                workspace, paths, ..
            }) if workspace.id == ws.id => Some((op.id, paths)),
            _ => None,
        })?
        .ok_or_else(|| anyhow::anyhow!("'{}' has no sync to revert", ws.name))
    }

    /// The newest merge of several workspaces into `name` (`merge --out`), as an operation id.
    pub fn latest_integration_of(&self, name: &str) -> Result<Uuid> {
        self.latest_op(|op| match op.undo {
            Some(Undo::Create {
                name: out,
                merged: Some(_),
            }) if out == name => Some(op.id),
            _ => None,
        })?
        .ok_or_else(|| anyhow::anyhow!("'{name}' has no merge to revert"))
    }

    /// The operation id, written files and deleted files of the latest merge of `name`.
    pub fn latest_merge_of(&self, name: &str) -> Result<(Uuid, Manifest, Vec<String>)> {
        self.latest_op(|op| match op.undo {
            Some(Undo::Promote {
                workspace,
                written,
                deleted,
                ..
            }) if workspace.name == name => Some((op.id, written, deleted)),
            _ => None,
        })?
        .ok_or_else(|| anyhow::anyhow!("'{name}' has no merge to revert"))
    }

    /// Where operation `op` keeps the files needed to undo it.
    pub fn undo_dir(&self, op: Uuid) -> PathBuf {
        self.root.join(".shadow/undo").join(op.to_string())
    }

    /// Give up the undo data of every operation but the latest one that can be
    /// undone, and delete the folders kept for them.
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
        staging: &Path,
        root_seen: &BTreeMap<String, Option<FileEntry>>,
    ) -> Result<Undo> {
        self.check_idle(ws)?;
        merger::check_links(staging, &self.root, writes)?;
        let backup = self.undo_dir(op).join("root");
        for rel in writes.iter().chain(deletes) {
            if merger::occupied(&self.root, rel) {
                cow::clone_entry(
                    &self.root.join(snapshot::rel_path(rel)),
                    &backup.join(snapshot::rel_path(rel)),
                )
                .with_context(|| format!("backing up '{rel}'"))?;
            }
        }
        // The merged files, so that a revert can merge against them later.
        let merged = self.undo_dir(op).join("merged");
        fs::create_dir_all(&merged)?;
        for rel in writes {
            let staged = staging.join(snapshot::rel_path(rel));
            if staged.symlink_metadata().is_ok() {
                cow::clone_entry(&staged, &merged.join(snapshot::rel_path(rel)))
                    .with_context(|| format!("saving the merged '{rel}'"))?;
            }
        }
        merger::check_not_open(&self.root, &[writes, deletes].concat())?;
        // Something saved since the merge read the project would be lost.
        merger::check_unchanged(&self.root, writes.iter().chain(deletes), root_seen)?;
        let mut written = Manifest::new();
        for rel in writes {
            if let Some(entry) = snapshot::entry(&staging.join(snapshot::rel_path(rel)), rel)? {
                written.insert(rel.clone(), entry);
            }
        }
        // Stored before the first file changes, so that a killed merge can be undone.
        let undo = Undo::Promote {
            workspace: ws.clone(),
            written: written.clone(),
            deleted: deletes.to_vec(),
            commits: self.commits_of(ws)?,
        };
        let marker = self.undo_dir(op).join(UNFINISHED);
        fs::create_dir_all(self.undo_dir(op))?;
        fs::write(&marker, "")?;
        self.db.put_operation(&OperationLog {
            id: op,
            operation: "promotion-merge".into(),
            timestamp: Utc::now(),
            details: Some(format!("merging '{}'", ws.name)),
            undo: Some(undo.clone()),
        })?;

        let applied = (|| {
            // Windows does not move a directory that a program works in. Find out
            // before the project is touched.
            if cfg!(windows) {
                self.set_aside(op, ws)?;
                self.bring_back(op, ws)?;
            }
            merger::apply(staging, &self.root, writes, deletes)?;
            self.set_aside(op, ws)?;
            // Read again: a check releases the database, so edits made meanwhile must survive.
            let mut merged = self
                .list()?
                .into_iter()
                .find(|w| w.id == ws.id)
                .unwrap_or_else(|| ws.clone());
            merged.status = WorkspaceStatus::Merged;
            self.db.put_workspace(&merged)?;
            for c in self.commits_of(ws)? {
                self.db.remove_commit(&c.id.to_string())?;
            }
            Ok(fs::remove_file(&marker)?)
        })();
        if let Err(err) = applied {
            return match self.unpromote(op, ws, &written, deletes) {
                Ok(()) => {
                    self.db.remove_operation(&op.to_string())?;
                    let _ = fs::remove_file(&marker);
                    Err(err)
                }
                Err(e) => Err(err.context(format!(
                    "the project is partly merged; the next shadow command tries again to \
                     roll it back ({e:#})"
                ))),
            };
        }
        self.log_event(
            "merged",
            ws,
            None,
            ws.summary.as_deref().unwrap_or_default(),
        );
        Ok(undo)
    }

    /// Put the project root and the workspace back as they were before merge `op`.
    ///
    /// Also copes with a merge that stopped half way: each file may be either
    /// as merged or as it was before.
    pub(super) fn unpromote(
        &self,
        op: Uuid,
        ws: &Workspace,
        written: &Manifest,
        deleted: &[String],
    ) -> Result<()> {
        let backup = self.undo_dir(op).join("root");
        for rel in written.keys().chain(deleted) {
            let now = merger::current(&self.root, rel)?;
            if now.as_ref() != written.get(rel) && now != merger::current(&backup, rel)? {
                anyhow::bail!(
                    "cannot undo the merge: '{rel}' has been changed since; `shadow revert {}` takes the merge back without undoing later work",
                    ws.name
                );
            }
        }
        // Only what differs from the backup: a rollback must not stop at a file it never changed.
        let mut changed = Vec::new();
        for rel in written.keys().chain(deleted) {
            if merger::current(&self.root, rel)? != merger::current(&backup, rel)? {
                changed.push(rel.clone());
            }
        }
        merger::check_not_open(&self.root, &changed)?;
        let (restore, remove): (Vec<String>, Vec<String>) = changed
            .into_iter()
            .partition(|rel| merger::occupied(&backup, rel));
        // `apply` moves files, so work from a copy: the backup must survive an interruption.
        let spare = self.undo_dir(op).join("restore");
        let _ = fs::remove_dir_all(&spare);
        for rel in &restore {
            cow::clone_entry(
                &backup.join(snapshot::rel_path(rel)),
                &spare.join(snapshot::rel_path(rel)),
            )
            .with_context(|| format!("copying the backup of '{rel}'"))?;
        }
        merger::apply(&spare, &self.root, &restore, &remove)?;
        if self.undo_dir(op).join("workspace").exists() {
            // A revert's merged copy is internal: undoing the revert discards it.
            if ws.internal {
                let _ = fs::remove_dir_all(self.undo_dir(op).join("workspace"));
            } else {
                self.bring_back(op, ws)?;
            }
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
        let dir = self.undo_dir(op);
        for rel in paths {
            put_back(&dir.join("ws"), &ws_dir, rel)?;
            put_back(&dir.join("base"), &ws_dir.join(BASELINE_DIR), rel)?;
        }
        snapshot::write_baseline(&ws_dir, baseline)?;
        let mut current = self
            .list()?
            .into_iter()
            .find(|w| w.id == ws.id)
            .with_context(|| format!("workspace '{}' no longer exists", ws.name))?;
        current.synced_at = ws.synced_at;
        self.db.put_workspace(&current)
    }

    /// Put back the baseline entries of `paths` that sync `op` of `ws` moved (`revert --sync`).
    pub fn restore_baseline(&self, op: Uuid, ws: &Workspace, paths: &[String]) -> Result<()> {
        let Some(Undo::Sync { baseline, .. }) = self.operation(&op.to_string())?.undo else {
            anyhow::bail!("operation {op} is not a sync");
        };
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

    /// Move a workspace's directory out of the way instead of deleting it.
    pub(super) fn set_aside(&self, op: Uuid, ws: &Workspace) -> Result<()> {
        let dir = self.undo_dir(op);
        fs::create_dir_all(&dir)?;
        if Path::new(&ws.path).exists() {
            // Waits for `status` and `diff` that are still reading the files, but not
            // forever: one writing into a paused pager would hold everyone up.
            let exclusive = self.reading_file()?;
            for i in 0..300 {
                match exclusive.try_lock() {
                    Err(fs::TryLockError::WouldBlock) => {
                        if i == 20 {
                            eprintln!("waiting for a `shadow status` or `shadow diff` to finish");
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    _ => break,
                }
            }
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

    /// Move the staged merge files of the workspace `name` (also `<a>+<b>`
    /// keys) into drop `op`'s undo folder. Best effort.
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

/// The records to delete so that at most `keep` remain: the earliest finished, never a `protected` one.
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
fn keep_entry(dir: &Path, saved: &Path, rel: &str) -> Result<()> {
    let src = dir.join(snapshot::rel_path(rel));
    // A folder in the way is never changed by a sync, so there is nothing to keep.
    if src.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        cow::clone_entry(&src, &saved.join(snapshot::rel_path(rel)))?;
    }
    Ok(())
}

/// Make `dir/rel` the copy kept in `saved/rel`, or remove it when none was kept.
fn put_back(saved: &Path, dir: &Path, rel: &str) -> Result<()> {
    let dst = dir.join(snapshot::rel_path(rel));
    match dst.symlink_metadata() {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => fs::remove_file(&dst)?,
        Err(_) => {}
    }
    let src = saved.join(snapshot::rel_path(rel));
    if src.symlink_metadata().is_ok() {
        cow::clone_entry(&src, &dst)?;
    }
    Ok(())
}

/// Move every entry of `from` into `to`. Best effort: a missing folder is fine.
fn move_entries(from: &Path, to: &Path) {
    let Ok(entries) = fs::read_dir(from) else {
        return;
    };
    let _ = fs::create_dir_all(to);
    for entry in entries.flatten() {
        let _ = fs::rename(entry.path(), to.join(entry.file_name()));
    }
}
