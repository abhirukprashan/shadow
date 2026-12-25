// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Bringing what changed in the project into a workspace.

use super::*;

/// Lists the paths the last sync left in conflict.
pub const SYNC_CONFLICTS: &str = ".shadow-sync-conflicts.json";

/// The workspace's own version of each sync conflict.
pub const SYNC_SIDES: &str = ".shadow-sync-sides";

/// The paths `ws` listed as sync conflicts, whether or not they still have markers.
pub(super) fn sync_listing(ws: &Workspace) -> Result<Vec<String>> {
    match fs::read(Path::new(&ws.path).join(SYNC_CONFLICTS)) {
        Ok(raw) => Ok(serde_json::from_slice(&raw)?),
        Err(_) => Ok(Vec::new()),
    }
}

/// Settle sync conflict `path` of `ws` by writing one side's whole file, then forget it.
pub(super) fn take_sync_side(
    engine: &Engine,
    ws: &Workspace,
    path: &str,
    side: &str,
) -> Result<()> {
    merger::sanitize_rel(path)?;
    let dir = PathBuf::from(&ws.path);
    if side == "edited" {
        check_edited(&dir.join(snapshot::rel_path(path)), path)?;
    } else {
        let blob = match side {
            "workspace" => Blob::read(&dir.join(SYNC_SIDES), path)?,
            "project" => Blob::read(engine.root(), path)?,
            _ => anyhow::bail!("--take must be 'workspace', 'project' or 'edited'"),
        };
        let blob = blob.with_context(|| format!("'{side}' has no file '{path}'"))?;
        blob.write(&dir, path)?;
    }
    let _ = fs::remove_file(dir.join(SYNC_SIDES).join(snapshot::rel_path(path)));
    let mut left = sync_listing(ws)?;
    left.retain(|p| p != path);
    list_conflicts(&dir, &left)
}

/// Write down the conflicts a sync left in the workspace at `dir`, or forget them when none are.
fn list_conflicts(dir: &Path, conflicts: &[String]) -> Result<()> {
    let listing = dir.join(SYNC_CONFLICTS);
    if conflicts.is_empty() {
        let _ = fs::remove_file(listing);
        let _ = fs::remove_dir_all(dir.join(SYNC_SIDES));
        return Ok(());
    }
    Ok(fs_utils::write_atomic(
        &listing,
        &serde_json::to_vec(conflicts)?,
    )?)
}

/// What a sync did: the paths it updated and the ones it left in conflict.
#[derive(Debug, Default, Serialize)]
pub struct SyncReport {
    pub updated: Vec<String>,
    pub conflicts: Vec<String>,
}

/// The sync conflicts of `ws` whose files still have conflict markers.
fn unresolved_sync_conflicts(ws: &Workspace) -> Result<Vec<String>> {
    let mut left = Vec::new();
    for rel in sync_listing(ws)? {
        merger::sanitize_rel(&rel)?;
        let file = Path::new(&ws.path).join(snapshot::rel_path(&rel));
        if fs::read(file).is_ok_and(|b| has_marker_line(&b)) {
            left.push(rel);
        }
    }
    Ok(left)
}

/// Refuse a merge while sync conflicts of `ws` are unresolved; once none are, forget them.
pub(super) fn sync_guard(ws: &Workspace) -> Result<()> {
    let left = unresolved_sync_conflicts(ws)?;
    if !left.is_empty() {
        anyhow::bail!(
            "'{}' has sync conflicts; resolve the sync conflicts in {} first",
            ws.name,
            left.join(", ")
        );
    }
    let _ = fs::remove_file(Path::new(&ws.path).join(SYNC_CONFLICTS));
    Ok(())
}

/// A folder where the file goes, or the other way round: the workspace keeps its own,
/// and it is a conflict.
fn blocked(dir: &Path, rel: &str) -> bool {
    let path = dir.join(snapshot::rel_path(rel));
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
        || path
            .ancestors()
            .skip(1)
            .take_while(|a| *a != dir)
            .any(|a| a.symlink_metadata().is_ok_and(|m| !m.is_dir()))
}

pub(super) fn remove_entry(dir: &Path, rel: &str) -> Result<()> {
    let path = dir.join(snapshot::rel_path(rel));
    if path.symlink_metadata().is_ok() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// What a sync will do.
struct SyncPlan {
    ws: Workspace,
    /// The baseline before it, without the paths ignored since.
    before: Manifest,
    steps: Vec<Step>,
}

/// One path of a sync.
struct Step {
    path: String,
    decision: Decision,
    /// The project's file, which becomes the workspace's baseline.
    theirs: Option<(Blob, FileEntry)>,
}

fn plan_sync(engine: &Engine, name: &str) -> Result<SyncPlan> {
    let ws = engine.find(name)?;
    crate::engine::workspace::check_not_copy(&ws)?;
    crate::engine::workspace::check_unfrozen(&ws)?;
    engine.check_idle(&ws)?;
    // Its baseline is its parent's work, which the project does not have yet.
    if ws.parent_id.is_some() {
        anyhow::bail!(
            "'{name}' was started from another workspace; sync works only on workspaces \
             started from the project"
        );
    }
    let left = unresolved_sync_conflicts(&ws)?;
    if !left.is_empty() {
        anyhow::bail!(
            "'{name}' has sync conflicts; resolve the sync conflicts in {} first",
            left.join(", ")
        );
    }
    let (root, ws_dir) = (engine.root(), PathBuf::from(&ws.path));
    let base_dir = engine.baseline_dir(&ws);
    let before = engine.baseline(&ws)?;
    let project = snapshot::compute(root)?;
    let ours = engine.workspace_manifest(&ws)?;
    // The rules arrive with the sync, and would hide these edits in the workspace too.
    changed_paths(engine, &ws, &before, &ours)?;

    // Untouched files that the project only hides keep their baseline, or they would look added.
    let (rules, mut seen) = (cow::ignore_rules(root), Default::default());
    let mut steps = Vec::new();
    for change in snapshot::diff(&before, &project) {
        let path = change.path;
        if cow::in_generated(root, &rules, &path, &mut seen) {
            continue;
        }
        merger::sanitize_rel(&path)?;
        let entry = project.get(&path);
        let theirs = Blob::read(root, &path)?;
        let fingerprint = fingerprint(&path, before.get(&path), ours.get(&path), entry);
        let decision = if blocked(&ws_dir, &path) {
            Decision::Conflict {
                hunks: binary_hunks(),
                staged: None,
                fingerprint,
            }
        } else {
            let versions = Versions {
                base: Blob::read(&base_dir, &path)?,
                ours: Blob::read(&ws_dir, &path)?,
                theirs: theirs.clone(),
            };
            let labels = Labels {
                ours: "workspace",
                theirs: "project",
            };
            versions.merge(labels, fingerprint)
        };
        steps.push(Step {
            path,
            decision,
            theirs: theirs.zip(entry.cloned()),
        });
    }
    Ok(SyncPlan { ws, before, steps })
}

/// Bring the project's changes into a workspace. Its baseline moves along, so a later merge
/// carries only the workspace's own work.
pub fn sync(engine: &Engine, name: &str) -> Result<SyncReport> {
    plan_sync(engine, name)?.apply(engine)
}

/// What `sync_clean` did: the paths it brought in, or the paths that conflict (nothing changed).
pub enum CleanSync {
    Updated(Vec<String>),
    Conflicts(Vec<String>),
}

/// Sync only when no path conflicts; otherwise change nothing and name the conflicting paths.
pub fn sync_clean(engine: &Engine, name: &str) -> Result<CleanSync> {
    let plan = plan_sync(engine, name)?;
    let conflicts: Vec<String> = plan
        .steps
        .iter()
        .filter(|step| matches!(step.decision, Decision::Conflict { .. }))
        .map(|step| step.path.clone())
        .collect();
    Ok(match conflicts.is_empty() {
        true => CleanSync::Updated(plan.apply(engine)?.updated),
        false => CleanSync::Conflicts(conflicts),
    })
}

impl SyncPlan {
    /// Carry it out, or put everything back if a step fails.
    fn apply(self, engine: &Engine) -> Result<SyncReport> {
        if self.steps.is_empty() {
            engine.mark_synced(&self.ws)?;
            return Ok(SyncReport::default());
        }
        let ws = &self.ws;
        // Undo puts back the whole baseline; `before` lacks the paths ignored since.
        let recorded = snapshot::recorded_baseline(Path::new(&ws.path))?;
        let op = Uuid::new_v4();
        let mut touched: Vec<String> = self.steps.iter().map(|s| s.path.clone()).collect();
        touched.push(SYNC_CONFLICTS.to_string());
        engine.keep_for_sync(op, ws, &touched)?;

        let report = self.write(engine).inspect_err(|_| {
            // Nothing is recorded yet: put back what was written so far.
            let _ = engine.unsync(op, ws, &touched, &recorded);
        })?;
        engine.finish_sync(op, ws, touched, recorded)?;
        Ok(report)
    }

    fn write(&self, engine: &Engine) -> Result<SyncReport> {
        let (ws_dir, base_dir) = (Path::new(&self.ws.path), engine.baseline_dir(&self.ws));
        let mut baseline = self.before.clone();
        let mut report = SyncReport::default();
        for Step {
            path,
            decision,
            theirs,
        } in &self.steps
        {
            match decision {
                Decision::Write(content) => {
                    content.write(ws_dir, path)?;
                    report.updated.push(path.clone());
                }
                Decision::Delete => {
                    remove_entry(ws_dir, path)?;
                    report.updated.push(path.clone());
                }
                // A file with markers replaces the workspace file.
                Decision::Conflict {
                    staged: Some(staged),
                    ..
                } if has_marker_line(&staged.bytes) => {
                    // Kept for `resolve --take workspace`, before the markers replace it.
                    if let Some(own) = Blob::read(ws_dir, path)? {
                        own.write(&ws_dir.join(SYNC_SIDES), path)?;
                    }
                    staged.write(ws_dir, path)?;
                    report.conflicts.push(path.clone());
                }
                // Anything else (binary, link) stays, with its old baseline, so that a merge
                // conflicts again.
                Decision::Conflict { .. } => {
                    report.conflicts.push(path.clone());
                    continue;
                }
            }
            match theirs {
                Some((blob, entry)) => {
                    blob.write(&base_dir, path)?;
                    baseline.insert(path.clone(), entry.clone());
                }
                None => {
                    remove_entry(&base_dir, path)?;
                    baseline.remove(path);
                }
            }
        }
        snapshot::write_baseline(ws_dir, &baseline)?;
        list_conflicts(ws_dir, &report.conflicts)?;
        Ok(report)
    }
}
