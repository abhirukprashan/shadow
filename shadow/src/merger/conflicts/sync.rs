// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Bringing what changed in the project into a workspace.

use super::*;

/// Name of the file in a workspace listing the paths its last sync left in conflict.
pub const SYNC_CONFLICTS: &str = ".shadow-sync-conflicts.json";

/// Folder in a workspace holding its own version of each sync conflict.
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
    let left: Vec<String> = sync_listing(ws)?
        .into_iter()
        .filter(|p| p != path)
        .collect();
    if left.is_empty() {
        let _ = fs::remove_file(dir.join(SYNC_CONFLICTS));
        let _ = fs::remove_dir_all(dir.join(SYNC_SIDES));
    } else {
        crate::co_w::fs_utils::write_atomic(
            &dir.join(SYNC_CONFLICTS),
            &serde_json::to_vec(&left)?,
        )?;
    }
    Ok(())
}

/// What a sync did: the paths it updated and the ones it left in conflict.
#[derive(Debug, Serialize)]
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

/// A folder where the file goes, or a file or link where a folder goes: the
/// workspace's shape wins, so sync keeps it and calls it a conflict.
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

/// Bring the project's changes since the workspace's baseline into the workspace.
///
/// Each changed path is merged like a workspace change: where only the project
/// changed it, the project's version is copied in. The baseline then moves to
/// the project's state, so a later merge carries only the workspace's own work.
/// What a sync would do: the project's changes since the baseline, decided per path.
struct SyncPlan {
    ws: Workspace,
    before: Manifest,
    project: Manifest,
    paths: Vec<String>,
    plan: Vec<(String, Decision, Option<Blob>)>,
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
    let paths: Vec<String> = snapshot::diff(&before, &project)
        .into_iter()
        .map(|c| c.path)
        .filter(|rel| !cow::in_generated(root, &rules, rel, &mut seen))
        .collect();
    let mut plan = Vec::new();
    for rel in &paths {
        merger::sanitize_rel(rel)?;
        let theirs = Blob::read(root, rel)?;
        let id = fingerprint(rel, before.get(rel), ours.get(rel), project.get(rel));
        if blocked(&ws_dir, rel) {
            plan.push((
                rel.clone(),
                Decision::Conflict(rel.clone(), binary_hunks(), None, id),
                theirs,
            ));
            continue;
        }
        let decision = merge_path(
            rel,
            Blob::read(&base_dir, rel)?,
            Blob::read(&ws_dir, rel)?,
            theirs.clone(),
            "workspace",
            "project",
            id,
        );
        plan.push((rel.clone(), decision, theirs));
    }
    Ok(SyncPlan {
        ws,
        before,
        project,
        paths,
        plan,
    })
}

pub fn sync(engine: &Engine, name: &str) -> Result<SyncReport> {
    let SyncPlan {
        ws,
        before,
        project,
        paths,
        plan,
    } = plan_sync(engine, name)?;
    if paths.is_empty() {
        engine.mark_synced(&ws)?;
        return Ok(SyncReport {
            updated: Vec::new(),
            conflicts: Vec::new(),
        });
    }
    apply_sync(engine, &ws, before, &project, paths, plan)
}

/// What `sync_clean` did: the paths it brought in, or the paths that conflict (nothing changed).
pub enum CleanSync {
    Updated(Vec<String>),
    Conflicts(Vec<String>),
}

/// Sync only when no path conflicts; otherwise change nothing and name the conflicting paths.
pub fn sync_clean(engine: &Engine, name: &str) -> Result<CleanSync> {
    let SyncPlan {
        ws,
        before,
        project,
        paths,
        plan,
    } = plan_sync(engine, name)?;
    let conflicts: Vec<String> = plan
        .iter()
        .filter(|(_, d, _)| matches!(d, Decision::Conflict(..)))
        .map(|(rel, _, _)| rel.clone())
        .collect();
    if !conflicts.is_empty() {
        return Ok(CleanSync::Conflicts(conflicts));
    }
    if paths.is_empty() {
        engine.mark_synced(&ws)?;
        return Ok(CleanSync::Updated(Vec::new()));
    }
    let report = apply_sync(engine, &ws, before, &project, paths, plan)?;
    Ok(CleanSync::Updated(report.updated))
}

fn apply_sync(
    engine: &Engine,
    ws: &Workspace,
    before: Manifest,
    project: &Manifest,
    paths: Vec<String>,
    plan: Vec<(String, Decision, Option<Blob>)>,
) -> Result<SyncReport> {
    let ws_dir = PathBuf::from(&ws.path);
    let base_dir = engine.baseline_dir(ws);
    // Undo puts back the whole baseline; `before` lacks the paths ignored since.
    let recorded = snapshot::recorded_baseline(&ws_dir)?;
    let op = Uuid::new_v4();
    let mut touched = paths.clone();
    touched.push(SYNC_CONFLICTS.to_string());
    engine.keep_for_sync(op, ws, &touched)?;

    let applied = (|| -> Result<SyncReport> {
        let mut baseline = before.clone();
        let mut report = SyncReport {
            updated: Vec::new(),
            conflicts: Vec::new(),
        };
        for (rel, decision, theirs) in plan {
            let advance = match decision {
                Decision::Write(_, content) => {
                    content.write(&ws_dir, &rel)?;
                    report.updated.push(rel.clone());
                    true
                }
                Decision::Delete(_) => {
                    remove_entry(&ws_dir, &rel)?;
                    report.updated.push(rel.clone());
                    true
                }
                // Markers: the staged file is what the user resolves. Anything else (binary, link)
                // keeps the workspace file, and its baseline stays so that a merge conflicts again.
                Decision::Conflict(_, _, Some(staged), _) if has_marker_line(&staged.bytes) => {
                    // Kept for `resolve --take workspace`, before the markers replace it.
                    if let Some(own) = Blob::read(&ws_dir, &rel)? {
                        own.write(&ws_dir.join(SYNC_SIDES), &rel)?;
                    }
                    staged.write(&ws_dir, &rel)?;
                    report.conflicts.push(rel.clone());
                    true
                }
                Decision::Conflict(..) => {
                    report.conflicts.push(rel.clone());
                    false
                }
            };
            if advance {
                match (theirs, project.get(&rel)) {
                    (Some(blob), Some(entry)) => {
                        blob.write(&base_dir, &rel)?;
                        baseline.insert(rel.clone(), entry.clone());
                    }
                    _ => {
                        remove_entry(&base_dir, &rel)?;
                        baseline.remove(&rel);
                    }
                }
            }
        }

        snapshot::write_baseline(&ws_dir, &baseline)?;
        let listing = ws_dir.join(SYNC_CONFLICTS);
        if report.conflicts.is_empty() {
            let _ = fs::remove_file(&listing);
            let _ = fs::remove_dir_all(ws_dir.join(SYNC_SIDES));
        } else {
            crate::co_w::fs_utils::write_atomic(&listing, &serde_json::to_vec(&report.conflicts)?)?;
        }
        Ok(report)
    })();
    let report = match applied {
        Ok(report) => report,
        Err(e) => {
            // Nothing is recorded yet: put back what was written so far.
            let _ = engine.unsync(op, ws, &touched, &recorded);
            return Err(e);
        }
    };
    engine.finish_sync(op, ws, touched, recorded)?;
    Ok(report)
}
