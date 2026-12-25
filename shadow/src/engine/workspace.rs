// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The central workspace engine.
//!
//! [`Engine`] ties together the CoW primitives, the `redb` metadata store, the
//! heartbeat liveness tracker and the manifest-based snapshotting. It is the
//! single entry point used by the CLI.

mod tasks;
mod undo;

pub use tasks::*;

use crate::co_w::cow;
use crate::co_w::fs_utils::retry_busy;
use crate::engine::heartbeat::Heartbeat;
use crate::engine::snapshot::{self, FileEntry, Manifest};
use crate::merger::merger;
use crate::storage::db::Db;
use crate::storage::models::{
    Commit, Details, OperationLog, TaskState, Undo, Workspace, WorkspaceStatus,
};
use crate::utils::fs::canonicalize;
use anyhow::{Context, Result};
use chrono::Utc;
use std::collections::BTreeMap;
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

/// Marks the undo directory of a merge that has not finished.
const UNFINISHED: &str = "unfinished";

/// Largest brief a task can be given.
pub const MAX_BRIEF: usize = 64 * 1024;

/// Root-relative locations owned by the engine.
#[derive(Clone)]
pub struct Engine {
    root: PathBuf,
    workspaces_dir: PathBuf,
    staging_dir: PathBuf,
    db_path: PathBuf,
    fs_name: String,
    db: Db,
    recovered: Option<String>,
    /// The agent running this command: the `by` of events that name no agent.
    actor: Option<String>,
    /// Whether the command runs as the chief, who may act on any led task.
    chief: bool,
}

impl Engine {
    /// The same engine, acting as `agent` (none for a person at the terminal).
    pub fn acting_as(mut self, agent: Option<&str>, chief: bool) -> Self {
        self.actor = agent.map(str::to_string);
        self.chief = chief;
        self
    }

    /// The agent running this command; none for a person at the terminal.
    pub fn actor(&self) -> Option<&str> {
        self.actor.as_deref()
    }

    /// Open the engine rooted at `root`, creating engine directories and the
    /// metadata store if they do not yet exist.
    pub fn open(root: &Path) -> Result<Self> {
        let workspaces_dir = root.join(".shadow-workspaces");
        let staging_dir = root.join(".shadow").join("staging");
        let db_path = root.join(".shadow/metadata.redb");

        // Creating the staging dir also creates its `.shadow` parent.
        fs::create_dir_all(&workspaces_dir)?;
        fs::create_dir_all(&staging_dir)?;
        for dir in [&workspaces_dir, &root.join(".shadow")] {
            let ignore = dir.join(".gitignore");
            if !ignore.exists() {
                fs::write(ignore, "*\n")?;
            }
        }

        let fs_name = crate::utils::fs::detect_fs_name(root);
        let db = Db::open(&db_path)?;

        let mut engine = Self {
            root: root.to_path_buf(),
            workspaces_dir,
            staging_dir,
            db_path,
            fs_name,
            db,
            recovered: None,
            actor: None,
            chief: false,
        };
        engine.recovered = engine.recover()?;
        engine.clean_creating()?;
        engine.clean_checks()?;
        engine.clean_temp_leftovers();
        Ok(engine)
    }

    /// Remove `write_atomic` temp files that a killed process left behind.
    fn clean_temp_leftovers(&self) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        let mut dirs = vec![self.root.clone(), self.root.join(".shadow")];
        if let Ok(entries) = fs::read_dir(&self.workspaces_dir) {
            dirs.extend(entries.flatten().map(|e| e.path()));
        }
        for dir in dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let stale = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t < old);
                if stale && cow::is_temp_leftover(&name.to_string_lossy()) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Remove the check copies of `merge --check` runs that were killed.
    fn clean_checks(&self) -> Result<()> {
        for copy in self.db.workspaces()?.into_iter().filter(|w| w.internal) {
            let copy = self.locate(copy);
            if !self.is_alive(&copy) {
                let _ = self.discard(&copy);
            }
        }
        // Copies whose record was never written (killed while being made) have no record to find them.
        let known: Vec<String> = self
            .db
            .workspaces()?
            .iter()
            .map(|w| Self::dir_name(&w.name, w.id))
            .collect();
        for entry in fs::read_dir(&self.workspaces_dir)?.flatten() {
            let dir = entry.file_name().to_string_lossy().into_owned();
            let copy = dir.starts_with("revert-") || dir.starts_with("check-");
            if copy && !known.contains(&dir) && !Heartbeat::new(&entry.path()).is_alive() {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        Ok(())
    }

    /// Roll back a merge that was killed half way. The open database proves
    /// that no other merge is running.
    fn recover(&self) -> Result<Option<String>> {
        let Ok(kept) = fs::read_dir(self.root.join(".shadow/undo")) else {
            return Ok(None);
        };
        for dir in kept {
            let dir = dir?;
            let marker = dir.path().join(UNFINISHED);
            if !marker.exists() {
                continue;
            }
            let id = dir.file_name().to_string_lossy().into_owned();
            let ops = self.db.operations()?;
            let Some(OperationLog {
                undo: Some(undo), ..
            }) = ops.into_iter().find(|op| op.id.to_string() == id)
            else {
                // Killed before anything was changed.
                fs::remove_file(&marker)?;
                continue;
            };
            let Undo::Promote {
                workspace,
                written,
                deleted,
                commits,
            } = undo
            else {
                continue;
            };
            let op = Uuid::parse_str(&id)?;
            let workspace = self.locate(workspace);
            if let Err(e) = self.unpromote(op, &workspace, &written, &deleted) {
                eprintln!(
                    "warning: an interrupted merge of '{}' left the project partly merged and could \
                     not be rolled back ({e:#}). The files it replaced are in {}. Delete {} once \
                     the project is as you want it.",
                    workspace.name,
                    dir.path().join("root").display(),
                    marker.display()
                );
                continue;
            }
            for c in &commits {
                self.db.put_commit(c)?;
            }
            self.db.remove_operation(&id)?;
            fs::remove_file(&marker)?;
            return Ok(Some(workspace.name));
        }
        Ok(None)
    }

    /// Remove the folders of `new` runs killed before they were recorded. A `new`
    /// still copying keeps a live heartbeat in its folder.
    fn clean_creating(&self) -> Result<()> {
        let Ok(markers) = fs::read_dir(self.root.join(".shadow/creating")) else {
            return Ok(());
        };
        let mut markers = markers.flatten().peekable();
        if markers.peek().is_none() {
            return Ok(());
        }
        let known: Vec<String> = self
            .list()?
            .iter()
            .map(|ws| Self::dir_name(&ws.name, ws.id))
            .collect();
        for marker in markers {
            let dir = marker.file_name().to_string_lossy().into_owned();
            let path = self.workspaces_dir.join(&dir);
            if Heartbeat::new(&path).is_alive() {
                continue; // another process is still filling it
            }
            if !known.contains(&dir) && path.exists() && fs::remove_dir_all(&path).is_err() {
                // In use: keep the marker, so that the next command tries again.
                continue;
            }
            let _ = fs::remove_file(marker.path());
        }
        Ok(())
    }

    /// The workspace whose interrupted merge was rolled back on opening.
    pub fn recovered(&self) -> Option<&str> {
        self.recovered.as_deref()
    }

    /// Find the project root for `start` by walking up its ancestors looking
    /// for an existing engine layout (`.shadow/metadata.redb`).
    ///
    /// This lets commands such as `shadow commit` work from inside a workspace
    /// directory, where the current directory is not itself the project root.
    pub fn discover(start: &Path) -> Option<PathBuf> {
        let start = canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
        for ancestor in start.ancestors() {
            if ancestor.join(".shadow/metadata.redb").exists() {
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

    /// Where the merge of the workspaces called `key` stages its files.
    pub fn staging_dir(&self, key: &str) -> PathBuf {
        self.staging_dir.join(key)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Path to the machine-readable conflict manifest.
    pub fn conflicts_json_path(&self, key: &str) -> PathBuf {
        self.root
            .join(".shadow")
            .join("conflicts")
            .join(format!("{key}.json"))
    }

    /// Directory holding the user's saved edits to conflicted files.
    pub fn resolutions_dir(&self) -> PathBuf {
        self.root.join(".shadow/resolved")
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Canonical directory name for a workspace (`<name>_<uuid>`).
    pub(crate) fn dir_name(name: &str, id: Uuid) -> String {
        format!("{name}_{id}")
    }

    /// Point a record at its directory as it is now: the project may have moved.
    fn locate(&self, mut ws: Workspace) -> Workspace {
        ws.path = self
            .workspaces_dir
            .join(Self::dir_name(&ws.name, ws.id))
            .to_string_lossy()
            .into_owned();
        ws
    }

    /// Create a new CoW workspace, optionally stacked on `parent`.
    ///
    /// The base tree (the parent workspace, or the project root when `parent`
    /// is `None`) is materialised via reflinks *and hashed in the same walk*,
    /// so the baseline manifest costs no extra tree traversal.
    pub fn create(&self, name: &str, parent: Option<&str>) -> Result<Workspace> {
        self.create_with(name, parent, &Details::default(), |_| Ok(()))
    }

    /// Whether `name` can be given to a new workspace.
    pub fn check_new_name(&self, name: &str) -> Result<()> {
        validate_workspace_name(name)?;
        let taken = |w: &Workspace| match cfg!(windows) {
            true => w.name.eq_ignore_ascii_case(name),
            false => w.name == name,
        };
        if let Some(ws) = self
            .list()?
            .iter()
            .find(|w| w.status == WorkspaceStatus::Active && taken(w))
        {
            anyhow::bail!("workspace '{}' already exists", ws.name);
        }
        Ok(())
    }

    /// Like [`Engine::create`], but runs `extra` on the new folder after it is
    /// filled and before the workspace is recorded. Its failure leaves nothing behind.
    pub fn create_with(
        &self,
        name: &str,
        parent: Option<&str>,
        details: &Details,
        extra: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Workspace> {
        let ws = self.create_unrecorded(name, parent, details, extra)?;
        let undo = Undo::Create {
            name: name.to_string(),
            merged: None,
        };
        self.record(
            Uuid::new_v4(),
            "new",
            format!("created workspace '{name}'"),
            Some(undo),
        )?;
        Ok(ws)
    }

    /// [`Engine::create_with`] without the undo record, for a folder that is not work to undo.
    pub fn create_unrecorded(
        &self,
        name: &str,
        parent: Option<&str>,
        details: &Details,
        extra: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Workspace> {
        for (what, text) in [
            ("owner", &details.owner),
            ("description", &details.description),
        ] {
            text.as_deref().map_or(Ok(()), |t| check_line(what, t))?;
        }
        if details.brief.as_ref().is_some_and(|b| b.len() > MAX_BRIEF) {
            anyhow::bail!("the brief is larger than 64 KiB");
        }
        self.check_new_name(name)?;

        let (base_dir, parent_id) = match parent {
            Some(p) => {
                let parent_ws = self.find(p)?;
                (PathBuf::from(&parent_ws.path), Some(parent_ws.id))
            }
            None => (self.root.clone(), None),
        };

        let id = Uuid::new_v4();
        let dir = Self::dir_name(name, id);
        let ws_path = self.workspaces_dir.join(&dir);
        // Lets the next open remove the folder if this `new` is killed.
        let creating = self.root.join(".shadow/creating");
        fs::create_dir_all(&creating)?;
        let marker = creating.join(&dir);
        fs::write(&marker, "")?;
        fs::create_dir_all(&ws_path)?;
        // Copying can take minutes: let other agents use the database meanwhile.
        // The heartbeat tells their cleanup that this folder is still being made.
        let alive = Heartbeat::new(&ws_path).start_refresher();
        self.db.release()?;
        if let Err(e) = self
            .fill(name, &base_dir, &ws_path, details.bare)
            .and_then(|()| extra(&ws_path))
            .and_then(|()| self.check_new_name(name))
        {
            drop(alive);
            let _ = fs::remove_dir_all(&ws_path);
            let _ = fs::remove_file(&marker);
            return Err(e);
        }
        let ws = Workspace {
            id,
            name: name.to_string(),
            parent_id,
            path: ws_path.to_string_lossy().to_string(),
            created_at: Utc::now(),
            status: WorkspaceStatus::Active,
            owner: details.owner.clone(),
            description: details.description.clone(),
            state: details.state,
            summary: None,
            state_at: details.state.map(|_| Utc::now()),
            synced_at: None,
            brief: details.brief.clone(),
            notes: Vec::new(),
            reviews: details.reviews.max(1),
            approvals: Vec::new(),
            reviewer: None,
            review_of: details.review_of,
            internal: details.internal,
            reviewed_hash: None,
            leader: details.leader.clone(),
            tags: details.tags.clone(),
        };
        self.save_logged(
            &ws,
            "created",
            None,
            details.brief.as_deref().unwrap_or_default(),
        )?;
        let _ = fs::remove_file(&marker);
        Ok(ws)
    }

    /// Fill a new workspace directory from `base_dir`.
    fn fill(&self, name: &str, base_dir: &Path, ws_path: &Path, bare: bool) -> Result<()> {
        let baseline = ws_path.join(BASELINE_DIR);
        let manifest = match bare {
            true => {
                fs::create_dir_all(&baseline)?;
                Manifest::new()
            }
            false => {
                let manifest = cow::materialize(base_dir, &baseline, ws_path)
                    .with_context(|| format!("copying '{name}' from base"))?;
                // Always the project's packages, even for a stacked workspace: links to
                // a parent's would break once the parent is merged or dropped.
                cow::link_packages(&self.root, ws_path)
                    .with_context(|| format!("linking installed packages into '{name}'"))?;
                manifest
            }
        };

        // Git run in here finds no repository instead of acting on the project.
        fs::write(
            ws_path.join(".git"),
            "gitdir: shadow-workspace-has-no-repository\n",
        )?;
        snapshot::write_baseline(ws_path, &manifest)?;
        Heartbeat::new(ws_path).write()
    }

    /// All known workspaces, oldest first.
    pub fn list(&self) -> Result<Vec<Workspace>> {
        Ok(self
            .db
            .workspaces()?
            .into_iter()
            .filter(|ws| !ws.internal)
            .map(|ws| self.locate(ws))
            .collect())
    }

    pub fn find(&self, name: &str) -> Result<Workspace> {
        // Every name-based command lands here, so checking up front covers
        // them all in one place. A folder name `<name>_<uuid>` (as in the path) is accepted too,
        // but only when no workspace has the exact name.
        let all = self.list()?;
        let active = |w: &&Workspace| w.status == WorkspaceStatus::Active;
        let exact = all
            .iter()
            .filter(active)
            .filter(|w| w.name == name)
            .max_by_key(|w| w.created_at);
        let (base, found) = match exact {
            Some(ws) => (name, Some(ws)),
            None => {
                let (base, id) = match name.rsplit_once('_').map(|(b, t)| (b, Uuid::parse_str(t))) {
                    Some((b, Ok(id))) if !b.is_empty() => (b, Some(id)),
                    _ => (name, None),
                };
                validate_workspace_name(base)?;
                let found = all
                    .iter()
                    .filter(active)
                    .filter(|w| w.name == base)
                    .filter(|w| id.is_none_or(|id| w.id == id))
                    .max_by_key(|w| w.created_at);
                (base, found)
            }
        };
        match found {
            Some(ws) if self.may_use(ws) => Ok(ws.clone()),
            Some(ws) => anyhow::bail!("'{}' is the review copy of another agent", ws.name),
            None => {
                let mut similar: Vec<&str> = all
                    .iter()
                    .filter(|w| w.status == WorkspaceStatus::Active && w.name != name)
                    .filter(|w| w.review_of.is_none() || self.may_use(w))
                    .map(|w| w.name.as_str())
                    .filter(|n| n.contains(base) || base.contains(n) || n.get(..3) == base.get(..3))
                    .collect();
                similar.sort_unstable();
                similar.dedup();
                similar.truncate(3);
                let hint = match similar.is_empty() {
                    true => String::new(),
                    false => format!(" (did you mean {}?)", similar.join(", ")),
                };
                anyhow::bail!("workspace '{base}' not found{hint}")
            }
        }
    }

    /// `ws`, or its review copy when the acting agent is its reviewer and it is in review.
    pub fn for_caller(&self, ws: Workspace) -> Result<Workspace> {
        match self.actor.as_deref() {
            Some(agent)
                if same(ws.reviewer.as_deref(), agent) && ws.state == Some(TaskState::Review) =>
            {
                let copy = review_copy_name(&ws.name, agent);
                self.find(&copy).map_err(|_| {
                    anyhow::anyhow!(
                        "your review copy is gone: run `shadow claim --role reviewer` again"
                    )
                })
            }
            _ => Ok(ws),
        }
    }

    /// A review copy is used by its reviewer, or by the chief, or with no agent named.
    fn may_use(&self, ws: &Workspace) -> bool {
        match (ws.review_of, self.actor.as_deref()) {
            (None, _) | (_, None) => true,
            _ if self.chief => true,
            (Some(_), Some(agent)) => ws
                .name
                .to_ascii_lowercase()
                .ends_with(&format!(".review-{}", agent.to_ascii_lowercase())),
        }
    }

    /// Apply `change` to the record of `ws` and save it.
    fn edit(
        &self,
        ws: &Workspace,
        change: impl FnOnce(&mut Workspace) -> Result<()>,
    ) -> Result<Workspace> {
        let mut ws = self.locate(ws.clone());
        change(&mut ws)?;
        self.db.put_workspace(&ws)?;
        Ok(ws)
    }

    /// Like `edit`, and the event `kind` is written in the same transaction.
    fn edit_logged(
        &self,
        ws: &Workspace,
        kind: &str,
        by: Option<&str>,
        text: &str,
        change: impl FnOnce(&mut Workspace) -> Result<()>,
    ) -> Result<Workspace> {
        let mut ws = self.locate(ws.clone());
        change(&mut ws)?;
        self.save_logged(&ws, kind, by, text)?;
        Ok(ws)
    }

    /// Save `ws` with its `kind` event in one transaction. Internal and review copies get no event.
    fn save_logged(&self, ws: &Workspace, kind: &str, by: Option<&str>, text: &str) -> Result<()> {
        if ws.internal || ws.review_of.is_some() {
            return self.db.put_workspace(ws);
        }
        self.db
            .put_workspace_event(ws, kind, by.or(self.actor.as_deref()), text)
    }

    /// Log a change to a task. Internal copies and review copies are not logged.
    pub fn log_event(&self, kind: &str, ws: &Workspace, by: Option<&str>, text: &str) {
        if ws.internal || ws.review_of.is_some() {
            return;
        }
        if let Err(e) = self
            .db
            .record_event(kind, ws, by.or(self.actor.as_deref()), text)
        {
            eprintln!("warning: could not log '{kind}' of '{}': {e:#}", ws.name);
        }
    }

    /// Remove a review copy with its checkpoints, outside the undo log: it is not work to undo.
    pub fn discard(&self, copy: &Workspace) -> Result<()> {
        self.check_idle(copy)?;
        for c in self.commits_of(copy)? {
            self.db.remove_commit(&c.id.to_string())?;
        }
        self.db
            .apply_workspace_changes(&[copy.id.to_string()], &[])?;
        retry_busy(|| fs::remove_dir_all(&copy.path))
            .with_context(|| format!("removing review copy '{}'", copy.name))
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

    /// Mark `ws` as in use until the returned file is closed. The system closes
    /// it even if shadow is killed, so a crash never blocks a workspace.
    pub fn hold(&self, ws: &Workspace) -> Result<fs::File> {
        let path = self.busy_path(ws);
        fs::create_dir_all(path.parent().unwrap_or(&self.root))?;
        let file = fs::File::create(path)?;
        file.lock_shared()?;
        Ok(file)
    }

    /// Take turns with other merges until the returned file is closed.
    pub fn merge_turn(&self) -> Result<fs::File> {
        // Let go of the database first: the merge holding the turn needs it back.
        self.db().release()?;
        let file = fs::File::create(self.root.join(".shadow/merge.lock"))?;
        if file.try_lock().is_err() {
            eprintln!("waiting for another merge to finish");
            file.lock()?;
        }
        Ok(file)
    }

    fn busy_path(&self, ws: &Workspace) -> PathBuf {
        self.root.join(".shadow/busy").join(ws.id.to_string())
    }

    /// Fail if a `shadow exec` or `shadow checkout` is running in `ws`.
    pub fn check_idle(&self, ws: &Workspace) -> Result<()> {
        let path = self.busy_path(ws);
        let Ok(file) = fs::File::open(&path) else {
            return Ok(());
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => anyhow::bail!(
                "workspace '{}' is in use by a running `shadow exec` or `shadow checkout`; \
                 try again when it has finished",
                ws.name
            ),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let _ = fs::remove_file(path);
        Ok(())
    }

    pub fn is_alive(&self, ws: &Workspace) -> bool {
        Heartbeat::new(Path::new(&ws.path)).is_alive()
    }

    pub fn baseline(&self, ws: &Workspace) -> Result<Manifest> {
        snapshot::baseline(Path::new(&ws.path))
    }

    /// Directory holding the workspace's pristine base tree (merge base).
    pub fn baseline_dir(&self, ws: &Workspace) -> PathBuf {
        Path::new(&ws.path).join(BASELINE_DIR)
    }

    /// Empty and recreate the staging directory, returning its path.
    pub fn reset_staging(&self, key: &str) -> Result<PathBuf> {
        let dir = self.staging_dir(key);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Load the current (live) manifest of a workspace's tracked files.
    pub fn workspace_manifest(&self, ws: &Workspace) -> Result<Manifest> {
        snapshot::compute(Path::new(&ws.path))
    }

    /// Save a checkpoint of the workspace whose directory contains `cwd`.
    pub fn commit(&self, cwd: &Path, message: &str) -> Result<Commit> {
        let ws = self.find_by_path(cwd)?;
        self.checkpoint_of(&ws, message)
    }

    /// Like `commit`, for a named workspace, which only its owner may commit.
    pub fn commit_as(&self, ws: &Workspace, message: &str) -> Result<Commit> {
        self.check_owner(ws)?;
        self.checkpoint_of(ws, message)
    }

    fn checkpoint_of(&self, ws: &Workspace, message: &str) -> Result<Commit> {
        check_unfrozen(ws)?;
        let (commit, _) = self.checkpoint(ws, message)?;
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
        for (rel, entry) in &mut manifest {
            if base.get(rel).is_some_and(|b| snapshot::same(b, entry)) {
                continue;
            }
            let saved = dir.join("files").join(snapshot::rel_path(rel));
            cow::clone_entry(&Path::new(&ws.path).join(snapshot::rel_path(rel)), &saved)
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
            .list()?
            .into_iter()
            .find(|w| w.id == commit.workspace_id && w.status == WorkspaceStatus::Active)
            .with_context(|| format!("the workspace of checkpoint {short} no longer exists"))?;
        check_unfrozen(&ws)?;
        self.check_idle(&ws)?;
        if ws.synced_at.is_some_and(|at| commit.timestamp < at) {
            anyhow::bail!(
                "checkpoint {short} was taken before the last sync and cannot be restored"
            );
        }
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
        // Unfiltered: a path ignored since the checkpoint was not copied into it either.
        let base = snapshot::recorded_baseline(ws_path)?;
        let op = Uuid::new_v4();
        let staged = self.undo_dir(op).join("restore");
        for rel in &writes {
            let source = if base
                .get(rel)
                .is_some_and(|b| snapshot::same(b, &wanted[rel]))
            {
                self.baseline_dir(&ws)
            } else {
                dir.join("files")
            };
            cow::clone_entry(
                &source.join(snapshot::rel_path(rel)),
                &staged.join(snapshot::rel_path(rel)),
            )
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
        let canonical = canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let all = self.list()?;
        all.into_iter()
            .filter(|w| {
                let ws_path =
                    canonicalize(Path::new(&w.path)).unwrap_or_else(|_| PathBuf::from(&w.path));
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
        self.check_idle(&ws)?;
        let reviewer = ws.reviewer.clone();

        // Detach children (CoW refcounts stay valid; lineage just changes).
        let detached: Vec<Workspace> = self
            .list()?
            .into_iter()
            .filter(|w| w.parent_id == Some(ws.id))
            .map(|mut child| {
                child.parent_id = None;
                child
            })
            .collect();

        let op = Uuid::new_v4();
        self.set_aside(op, &ws)?;
        self.set_aside_staged(op, name);
        self.db
            .apply_workspace_changes(&[ws.id.to_string()], &detached)?;
        self.log_event("dropped", &ws, None, "");
        let commits = self.commits_of(&ws)?;
        let undo = Undo::Drop {
            // Its review copy is gone for good, so undo must not bring back the reservation.
            workspace: Workspace {
                reviewer: None,
                ..ws
            },
            children: detached.iter().map(|c| c.id).collect(),
            commits: commits.clone(),
        };
        self.record(
            op,
            "drop",
            format!("dropped workspace '{name}'"),
            Some(undo),
        )?;
        // Only now: the undo record above is what brings them back.
        for c in &commits {
            self.db.remove_commit(&c.id.to_string())?;
        }
        self.drop_review_copy(name, reviewer.as_deref());
        Ok(())
    }

    /// The checkpoints of `ws` in the log.
    fn commits_of(&self, ws: &Workspace) -> Result<Vec<Commit>> {
        Ok(self
            .db
            .commits()?
            .into_iter()
            .filter(|c| c.workspace_id == ws.id)
            .collect())
    }

    fn reading_file(&self) -> Result<fs::File> {
        Ok(fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.root.join(".shadow/reading"))?)
    }

    /// Shared lock held while reading workspace files without the database.
    pub fn reading_lock(&self) -> Result<fs::File> {
        let file = self.reading_file()?;
        file.lock_shared()?;
        Ok(file)
    }

    /// A sync that changed nothing: the task is caught up, with no undo record.
    pub fn mark_synced(&self, ws: &Workspace) -> Result<()> {
        let mut current = self.locate(ws.clone());
        current.synced_at = Some(Utc::now());
        self.db.put_workspace(&current)
    }

    /// Log a finished sync of `paths`, which `ws` had before it, so `shadow undo` can reverse it.
    pub fn finish_sync(
        &self,
        op: Uuid,
        ws: &Workspace,
        paths: Vec<String>,
        baseline: Manifest,
    ) -> Result<()> {
        let mut current = self.locate(ws.clone());
        current.synced_at = Some(Utc::now());
        self.db.put_workspace(&current)?;
        self.log_event("synced", &current, None, &format!("{} files", paths.len()));
        let mut after = Manifest::new();
        for rel in &paths {
            let path = Path::new(&ws.path).join(snapshot::rel_path(rel));
            if let Some(entry) = snapshot::entry(&path, rel)? {
                after.insert(rel.clone(), entry);
            }
        }
        // The synced files as they are now, so that a later `revert --sync` can merge against them.
        for rel in &paths {
            let path = Path::new(&ws.path).join(snapshot::rel_path(rel));
            // A folder is not kept: a later `revert --sync` merges files only.
            if path.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                let kept = self
                    .undo_dir(op)
                    .join("merged")
                    .join(snapshot::rel_path(rel));
                cow::clone_entry(&path, &kept)?;
            }
        }
        let undo = Undo::Sync {
            workspace: ws.clone(),
            paths,
            baseline,
            after,
        };
        self.record(
            op,
            "sync",
            format!("synced '{}' from the project", ws.name),
            Some(undo),
        )
    }

    /// Remove the records whose folder is gone, and say how many there were.
    pub fn reconcile(&self) -> Result<usize> {
        fs::create_dir_all(&self.workspaces_dir)?;
        let mut pruned = 0;
        for ws in self.db.workspaces()? {
            // A merged record has no folder on purpose: it is kept as history.
            if ws.status == WorkspaceStatus::Merged {
                continue;
            }
            // The directory is named after the record, wherever the project now lives.
            let dir = self.workspaces_dir.join(Self::dir_name(&ws.name, ws.id));
            if !dir.exists() {
                self.db.remove_workspace(&ws.id.to_string())?;
                pruned += 1;
            }
        }
        Ok(pruned)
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
mod tests;
