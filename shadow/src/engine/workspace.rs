// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The central workspace engine.
//!
//! [`Engine`] ties together the CoW primitives, the `redb` metadata store, the
//! heartbeat liveness tracker and the manifest-based snapshotting. It is the
//! single entry point used by the CLI.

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

/// How much history is kept: finished records, operations, events, and merges whose files stay for `revert`.
const KEEP_RECORDS: usize = 200;
const KEEP_OPERATIONS: usize = 1000;
const KEEP_EVENTS: u64 = 5000;
const KEEP_MERGE_FILES: usize = 50;

/// The records to delete so that at most `keep` remain: the earliest finished, never a `protected` one.
fn records_to_drop(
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
        crate::co_w::fs_utils::write_atomic(
            &ws_path.join(BASELINE_FILE),
            &serde_json::to_vec(&manifest)?,
        )?;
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

    /// Hand a working task to review. Only its owner may, when it has one.
    pub fn promote(&self, ws: &Workspace, agent: Option<&str>, text: &str) -> Result<Workspace> {
        check_line("summary", text)?;
        check_not_copy(ws)?;
        check_owner(ws, agent)?;
        anyhow::ensure!(
            ws.state == Some(TaskState::Working),
            "'{}' is not a working task; only one can be promoted",
            ws.name
        );
        self.check_idle(ws)?;
        // Catch up first, so the reviewed hash pins what the project will merge.
        if ws.parent_id.is_none()
            && let crate::merger::conflicts::CleanSync::Conflicts(paths) =
                crate::merger::conflicts::sync_clean(self, &ws.name)?
        {
            anyhow::bail!(
                "'{}' is behind the project and conflicts in {}: run `shadow sync {}`, fix them, then promote",
                ws.name,
                paths.join(", "),
                ws.name
            );
        }
        let fresh = self.find(&ws.name)?;
        let ws = &fresh;
        let hash = self.reviewed_hash_of(ws)?;
        self.edit_logged(ws, "promoted", agent, text, |w| {
            w.approvals.clear();
            w.reviewed_hash = Some(hash);
            // Whoever promotes owns the work, so it cannot also approve it.
            if w.owner.is_none() {
                w.owner = agent.map(str::to_string);
            }
            w.move_to(TaskState::Review, agent, "promote", text);
            Ok(())
        })
    }

    /// The hash of the task's files as they are now, to pin what reviewers look at.
    fn reviewed_hash_of(&self, ws: &Workspace) -> Result<String> {
        let manifest = self.workspace_manifest(ws)?;
        Ok(snapshot::sha256(&serde_json::to_vec(&manifest)?))
    }

    /// Whether the files of a promoted task changed after `promote` pinned them.
    pub fn changed_since_review(&self, ws: &Workspace) -> Result<bool> {
        Ok(match &ws.reviewed_hash {
            Some(hash) => self.reviewed_hash_of(ws)? != *hash,
            None => false,
        })
    }

    /// Approve a promoted task as `agent`, who is not its owner. Enough approvals approve it.
    pub fn approve(&self, ws: &Workspace, agent: Option<&str>, text: &str) -> Result<Workspace> {
        check_line("summary", text)?;
        let agent = agent.context("approve needs --agent <name>")?;
        anyhow::ensure!(
            !same(ws.owner.as_deref(), agent),
            "'{}' is owned by '{agent}'; an owner cannot approve its own work",
            ws.name
        );
        anyhow::ensure!(
            ws.state == Some(TaskState::Review),
            "'{}' is not in review; only a promoted task can be approved",
            ws.name
        );
        anyhow::ensure!(
            !ws.approvals.iter().any(|a| a.eq_ignore_ascii_case(agent)),
            "'{agent}' has already approved '{}'",
            ws.name
        );
        anyhow::ensure!(
            ws.reviewer
                .as_deref()
                .is_none_or(|r| r.eq_ignore_ascii_case(agent)),
            "'{}' is reserved for reviewer '{}'",
            ws.name,
            ws.reviewer.as_deref().unwrap_or_default()
        );
        check_not_copy(ws)?;
        self.check_idle(ws)?;
        anyhow::ensure!(
            !self.changed_since_review(ws)?,
            "'{}' changed after it was promoted; it must be demoted and promoted again",
            ws.name
        );
        let done = self.edit_logged(ws, "approved", Some(agent), text, |w| {
            w.approvals.push(agent.to_string());
            w.reviewer = None;
            w.log(Some(agent), "approve", text);
            if w.approvals.len() as u32 >= w.reviews_needed() {
                w.state = Some(TaskState::Approved);
                w.state_at = Some(Utc::now());
            }
            Ok(())
        })?;
        self.drop_review_copy(&ws.name, ws.reviewer.as_deref());
        Ok(done)
    }

    /// Send a promoted task back to work with the reviewer's findings.
    pub fn demote(&self, ws: &Workspace, agent: Option<&str>, text: &str) -> Result<Workspace> {
        self.send_back(ws, agent, text, "demoted")
    }

    /// Demote a promoted task, writing the event `kind` (the merge queue writes `sent_back` only).
    pub fn send_back(
        &self,
        ws: &Workspace,
        agent: Option<&str>,
        text: &str,
        kind: &str,
    ) -> Result<Workspace> {
        check_line("summary", text)?;
        anyhow::ensure!(
            matches!(ws.state, Some(TaskState::Review | TaskState::Approved)),
            "'{}' is not in review; only a promoted task can be demoted",
            ws.name
        );
        anyhow::ensure!(
            agent.is_none_or(|a| !same(ws.owner.as_deref(), a)),
            "'{}' is owned by '{}'; an owner cannot demote its own work",
            ws.name,
            agent.unwrap_or_default()
        );
        check_not_copy(ws)?;
        let done = self.edit_logged(ws, kind, agent, text, |w| {
            w.approvals.clear();
            w.reviewer = None;
            w.reviewed_hash = None;
            w.move_to(TaskState::Working, agent, "demote", text);
            Ok(())
        })?;
        self.drop_review_copy(&ws.name, ws.reviewer.as_deref());
        Ok(done)
    }

    /// Mark the task as failed. Only its owner may, when it has one.
    pub fn fail(&self, ws: &Workspace, agent: Option<&str>, text: &str) -> Result<Workspace> {
        check_line("summary", text)?;
        check_not_copy(ws)?;
        check_owner(ws, agent)?;
        anyhow::ensure!(
            ws.state == Some(TaskState::Working),
            "'{}' is not a working task",
            ws.name
        );
        let done = self.edit_logged(ws, "failed", agent, text, |w| {
            w.reviewer = None;
            w.reviewed_hash = None;
            w.move_to(TaskState::Failed, agent, "fail", text);
            Ok(())
        })?;
        self.drop_review_copy(&ws.name, ws.reviewer.as_deref());
        Ok(done)
    }

    /// Record the final note of a promotion, on the merged record of `name`.
    /// The newest merged record of the workspace called `name`.
    pub fn merged_record(&self, name: &str) -> Result<Option<Workspace>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|w| w.name == name && w.status == WorkspaceStatus::Merged)
            .max_by_key(|w| w.created_at))
    }

    pub fn note_merged(&self, name: &str, agent: Option<&str>, text: &str) -> Result<()> {
        if let Some(ws) = self.merged_record(name)? {
            self.edit(&ws, |w| {
                w.log(agent, "merge", text);
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Hand the oldest task that needs an owner (or, as `reviewer`, a review) to `agent`.
    /// A reviewer also gets a copy of the task to test in.
    /// `only` limits the claim to that one workspace.
    pub fn claim(
        &self,
        agent: &str,
        reviewer: bool,
        tags: &[String],
        only: Option<Uuid>,
    ) -> Result<Option<Workspace>> {
        let agent = agent_name(agent)?;
        let agent = agent.as_str();
        if reviewer {
            // Fails before the task is claimed if the name cannot make a copy.
            validate_workspace_name(&review_copy_name("x", agent))?;
        }
        let claimed = self.db.claim_workspace(
            |w| {
                let active = w.status == WorkspaceStatus::Active && w.review_of.is_none();
                let eligible = if reviewer {
                    active
                        && w.state == Some(TaskState::Review)
                        && !same(w.owner.as_deref(), agent)
                        && w.reviewer.is_none()
                        && !w.approvals.iter().any(|a| a.eq_ignore_ascii_case(agent))
                        && validate_workspace_name(&review_copy_name(&w.name, agent)).is_ok()
                } else {
                    active && w.state == Some(TaskState::Working) && w.owner.is_none()
                };
                let wanted = only.is_none_or(|id| w.id == id);
                (wanted && eligible && tags.iter().all(|t| w.tags.contains(t))).then(|| {
                    let mut w = w.clone();
                    if reviewer {
                        w.reviewer = Some(agent.to_string());
                    } else {
                        w.owner = Some(agent.to_string());
                    }
                    w.log(
                        Some(agent),
                        "claim",
                        if reviewer { "reviewer" } else { "worker" },
                    );
                    w
                })
            },
            (
                "claimed",
                Some(agent),
                if reviewer { "reviewer" } else { "worker" },
            ),
        )?;
        let Some(ws) = claimed else {
            return Ok(None);
        };
        if reviewer {
            let copy = review_copy_name(&ws.name, agent);
            let details = Details {
                review_of: Some(ws.id),
                ..Details::default()
            };
            if let Err(e) = self.create_with(&copy, Some(&ws.name), &details, |_| Ok(())) {
                self.edit(&ws, |w| {
                    w.reviewer = None;
                    Ok(())
                })?;
                return Err(e);
            }
        }
        Ok(Some(self.locate(ws)))
    }

    /// Give back a task `agent` owns, or the review it is reserved for, to the queue.
    pub fn release(&self, ws: &Workspace, agent: &str, text: &str) -> Result<Workspace> {
        check_line("note", text)?;
        let is_reviewer = same(ws.reviewer.as_deref(), agent);
        anyhow::ensure!(
            is_reviewer || same(ws.owner.as_deref(), agent),
            "'{}' is not held by '{agent}'",
            ws.name
        );
        check_not_copy(ws)?;
        anyhow::ensure!(
            is_reviewer || ws.state == Some(TaskState::Working),
            "'{}' is under review; only its reviewer can release it",
            ws.name
        );
        let done = self.edit_logged(ws, "released", Some(agent), text, |w| {
            if is_reviewer {
                w.reviewer = None;
            } else {
                w.owner = None;
            }
            w.log(Some(agent), "release", text);
            Ok(())
        })?;
        if is_reviewer {
            self.drop_review_copy(&ws.name, Some(agent));
        }
        Ok(done)
    }

    /// Tag a workspace: `add` is checked, the result is capped at [`MAX_TAGS`].
    pub fn tag(
        &self,
        ws: &Workspace,
        by: Option<&str>,
        add: &[String],
        remove: &[String],
    ) -> Result<Workspace> {
        check_not_copy(ws)?;
        let add: Vec<String> = add.iter().map(|t| validate_tag(t)).collect::<Result<_>>()?;
        let remove: Vec<String> = remove.iter().map(|t| t.to_ascii_lowercase()).collect();
        let mut tags: Vec<String> = ws
            .tags
            .iter()
            .filter(|t| !remove.contains(t))
            .cloned()
            .collect();
        for t in add {
            if !tags.contains(&t) {
                tags.push(t);
            }
        }
        anyhow::ensure!(
            tags.len() <= MAX_TAGS,
            "'{}' can have at most {MAX_TAGS} tags",
            ws.name
        );
        let text = tags.join(" ");
        self.edit_logged(ws, "tagged", by, &text, |w| {
            w.tags = tags;
            Ok(())
        })
    }

    /// Give the task to `agent`, which takes over as its owner; `lead` hands it to another leader.
    pub fn reassign(
        &self,
        ws: &Workspace,
        by: Option<&str>,
        agent: &str,
        lead: Option<&str>,
    ) -> Result<Workspace> {
        let agent = agent_name(agent)?;
        let lead = lead.map(agent_name).transpose()?;
        check_not_copy(ws)?;
        anyhow::ensure!(ws.state.is_some(), "'{}' is not a task", ws.name);
        let text = match &lead {
            Some(lead) => format!("owner is now {agent}, led by {lead}"),
            None => format!("owner is now {agent}"),
        };
        self.edit_logged(ws, "reassigned", by, &text, |w| {
            w.owner = Some(agent.clone());
            if let Some(lead) = &lead {
                w.leader = Some(lead.clone());
            }
            w.log(by, "reassign", &text);
            Ok(())
        })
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

    /// Remove the review copy `reviewer` made of task `name`, if any. Only warns on
    /// failure: the task record already changed, and the copy can be dropped later.
    pub fn drop_review_copy(&self, name: &str, reviewer: Option<&str>) {
        let Some(reviewer) = reviewer else { return };
        let Ok(copy) = self.find(&review_copy_name(name, reviewer)) else {
            return;
        };
        if let Err(e) = self.discard(&copy) {
            eprintln!(
                "warning: could not remove review copy '{}': {e:#}",
                copy.name
            );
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

    /// A merged task has no reviewer any more: clear it and remove its review copy.
    pub fn end_review(&self, ws: &Workspace) -> Result<()> {
        let Some(reviewer) = &ws.reviewer else {
            return Ok(());
        };
        if let Some(mut current) = self.list()?.into_iter().find(|w| w.id == ws.id) {
            current.reviewer = None;
            self.db.put_workspace(&current)?;
        }
        self.drop_review_copy(&ws.name, Some(reviewer));
        Ok(())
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

    /// Like `commit`, for a named workspace; `agent` must own it.
    pub fn commit_as(&self, ws: &Workspace, agent: Option<&str>, message: &str) -> Result<Commit> {
        check_owner(ws, agent)?;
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

    /// Where operation `op` keeps the files needed to undo it.
    pub fn undo_dir(&self, op: Uuid) -> PathBuf {
        self.root.join(".shadow/undo").join(op.to_string())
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

    /// Move a workspace's directory out of the way instead of deleting it.
    fn set_aside(&self, op: Uuid, ws: &Workspace) -> Result<()> {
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
    fn set_aside_staged(&self, op: Uuid, name: &str) {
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
        crate::co_w::fs_utils::write_atomic(
            &ws_dir.join(BASELINE_FILE),
            &serde_json::to_vec(baseline)?,
        )?;
        let mut current = self
            .list()?
            .into_iter()
            .find(|w| w.id == ws.id)
            .with_context(|| format!("workspace '{}' no longer exists", ws.name))?;
        current.synced_at = ws.synced_at;
        self.db.put_workspace(&current)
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
        // Best effort: the operation is done, and the next command tries again.
        let _ = self.forget_old(id);
        Ok(())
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
            check_lead(ws, self.actor.as_deref(), self.chief)?;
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
        for rel in writes.iter().chain(deletes) {
            let now = match merger::occupied(&self.root, rel) {
                true => snapshot::entry(&self.root.join(snapshot::rel_path(rel)), rel)?,
                false => None,
            };
            if root_seen.get(rel).is_some_and(|seen| *seen != now) {
                anyhow::bail!(
                    "'{rel}' changed in the project during the merge; nothing was merged, \
                     try again"
                );
            }
        }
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
    fn unpromote(
        &self,
        op: Uuid,
        ws: &Workspace,
        written: &Manifest,
        deleted: &[String],
    ) -> Result<()> {
        let backup = self.undo_dir(op).join("root");
        let current = |dir: &Path, rel: &str| match merger::occupied(dir, rel) {
            true => snapshot::entry(&dir.join(snapshot::rel_path(rel)), rel),
            false => Ok(None),
        };
        for rel in written.keys().chain(deleted) {
            let now = current(&self.root, rel)?;
            if now.as_ref() != written.get(rel) && now != current(&backup, rel)? {
                anyhow::bail!(
                    "cannot undo the merge: '{rel}' has been changed since; `shadow revert {}` takes the merge back without undoing later work",
                    ws.name
                );
            }
        }
        // Only what differs from the backup: a rollback must not stop at a file it never changed.
        let mut changed = Vec::new();
        for rel in written.keys().chain(deleted) {
            if current(&self.root, rel)? != current(&backup, rel)? {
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

    /// Put back the baseline entries of `paths` that sync `op` of `ws` moved (`revert --sync`).
    pub fn restore_baseline(&self, op: Uuid, ws: &Workspace, paths: &[String]) -> Result<()> {
        let Some(Undo::Sync { baseline, .. }) = self.operation(&op.to_string())?.undo else {
            anyhow::bail!("operation {op} is not a sync");
        };
        let ws_dir = PathBuf::from(&self.locate(ws.clone()).path);
        let file = ws_dir.join(BASELINE_FILE);
        let mut current: Manifest = serde_json::from_slice(&fs::read(&file)?)?;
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
        Ok(crate::co_w::fs_utils::write_atomic(
            &file,
            &serde_json::to_vec(&current)?,
        )?)
    }

    /// The filesystem name for this project's root (cached at open).
    pub fn fs_name(&self) -> &str {
        &self.fs_name
    }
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

/// Owner, description and summary are one line of visible text.
pub fn check_line(what: &str, text: &str) -> Result<()> {
    // Invisible and direction-changing characters could make `status` lie.
    if text.trim().is_empty() || text.chars().count() > 200 || text.chars().any(hidden_char) {
        anyhow::bail!("{what} must be one line of at most 200 visible characters");
    }
    Ok(())
}

/// Control and invisible or direction-changing characters, which `check_line` refuses.
pub fn hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
}

/// Agent names compare without case: records from before names were lowercased.
pub fn same(name: Option<&str>, agent: &str) -> bool {
    name.is_some_and(|n| n.eq_ignore_ascii_case(agent))
}

/// Only the owner of a task may act on it, when it has one.
fn check_owner(ws: &Workspace, agent: Option<&str>) -> Result<()> {
    match &ws.owner {
        Some(owner) if !agent.is_some_and(|a| a.eq_ignore_ascii_case(owner)) => {
            anyhow::bail!(
                "'{}' is owned by '{owner}'; act as it with --agent {owner}",
                ws.name
            )
        }
        _ => Ok(()),
    }
}

/// A task under review is frozen: its files are what the reviewers look at.
pub fn check_unfrozen(ws: &Workspace) -> Result<()> {
    anyhow::ensure!(
        !matches!(ws.state, Some(TaskState::Review | TaskState::Approved)),
        "'{}' is in review; it was promoted, wait for approve or demote",
        ws.name
    );
    Ok(())
}

/// A review copy is for testing a task; it is not a task itself.
pub fn check_not_copy(ws: &Workspace) -> Result<()> {
    if ws.review_of.is_some() {
        let task = ws
            .name
            .rsplit_once(".review-")
            .map_or(ws.name.as_str(), |(t, _)| t);
        anyhow::bail!("'{}' is a review copy of '{task}'", ws.name);
    }
    Ok(())
}

/// The workspace a reviewer `agent` works in on the task `ws`.
pub fn review_copy_name(ws: &str, agent: &str) -> String {
    format!("{ws}.review-{agent}")
}

/// Agent names are stored lowercase, so `Bob` and `bob` are the same agent.
pub fn agent_name(name: &str) -> Result<String> {
    let ok = (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    anyhow::ensure!(
        ok,
        "agent names are letters, digits, '.', '-' and '_' (up to 64)"
    );
    Ok(name.to_ascii_lowercase())
}

/// Most tags a workspace can carry.
pub const MAX_TAGS: usize = 10;

/// A tag is a label of letters, digits, `-` and `_` (up to 30); it is stored lowercased.
pub fn validate_tag(tag: &str) -> Result<String> {
    let ok = (1..=30).contains(&tag.len())
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    anyhow::ensure!(
        ok,
        "tags are letters, digits, '-' and '_' (up to 30 characters): '{tag}'"
    );
    Ok(tag.to_ascii_lowercase())
}

/// A task with a leader is in that leader's hands: only it, or the chief, may act on it.
pub fn check_lead(ws: &Workspace, agent: Option<&str>, chief: bool) -> Result<()> {
    let Some(lead) = ws.leader.as_deref() else {
        return Ok(());
    };
    // A caller with no agent name is a person at the terminal, who acts as the chief.
    anyhow::ensure!(
        chief || agent.is_none() || same(Some(lead), agent.unwrap_or_default()),
        "'{}' is led by '{lead}'; only {lead} or the chief (--chief) can do that",
        ws.name
    );
    Ok(())
}

/// `check_lead`, but the task's owner (its worker) may also act on its own task.
pub fn check_lead_or_owner(ws: &Workspace, agent: Option<&str>, chief: bool) -> Result<()> {
    if agent.is_some() && same(ws.owner.as_deref(), agent.unwrap_or_default()) {
        return Ok(());
    }
    check_lead(ws, agent, chief)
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

#[cfg(test)]
mod prune_tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn records_drop_by_finish_time_and_skip_protected_ones() {
        let at = |s: i64| Utc.timestamp_opt(s, 0).unwrap();
        let (a, b, c, d) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        // Listed out of finish order: `a` finished last, `c` first.
        let finished = [(a, at(40)), (b, at(20)), (c, at(10)), (d, at(30))];
        let none = std::collections::HashSet::new();
        assert_eq!(records_to_drop(&finished, &none, 2), vec![c, b]);
        // The earliest is protected (undo data still kept): the next ones go instead.
        let protected: std::collections::HashSet<Uuid> = [c].into();
        assert_eq!(records_to_drop(&finished, &protected, 2), vec![b, d]);
        assert!(records_to_drop(&finished, &none, 4).is_empty());
    }
}
