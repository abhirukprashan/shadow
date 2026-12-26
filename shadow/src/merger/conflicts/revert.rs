// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Taking a merge back out of the project after others came on top of it.

use super::*;

/// Take back the latest merge of `name` with a new merge, so later work and undo still work.
pub fn revert(engine: &Engine, name: &str, check: Option<&Check>) -> Result<MergeReport> {
    crate::engine::workspace::validate_workspace_name(name)?;
    // The plans read the project, so they are made under the merge turn.
    let _turn = engine.merge_turn()?;
    let merge = engine.latest_op(
        |op| matches!(&op.undo, Some(Undo::Promote { workspace, .. }) if workspace.name == name),
    )?;
    let op = match merge {
        Some(op) => op,
        None => engine
            .latest_op(|op| {
                matches!(&op.undo, Some(Undo::Create { name: out, merged: Some(_) }) if out == name)
            })?
            .with_context(|| format!("'{name}' has no merge to revert"))?,
    };
    take_back(engine, op, name, check)
}

/// Take back the newest sync of `name` inside that workspace (`revert --sync`).
pub fn revert_sync(engine: &Engine, name: &str) -> Result<MergeReport> {
    crate::engine::workspace::validate_workspace_name(name)?;
    let _turn = engine.merge_turn()?;
    let ws = engine.find(name)?;
    let op = engine
        .latest_op(
            |op| matches!(&op.undo, Some(Undo::Sync { workspace, .. }) if workspace.id == ws.id),
        )?
        .with_context(|| format!("'{}' has no sync to revert", ws.name))?;
    take_back(engine, op, name, None)
}

/// The workspace an operation (by id or prefix) was about, for the lead check of `revert --op`.
pub fn op_workspace(engine: &Engine, prefix: &str) -> Result<String> {
    workspace_of(&engine.operation(prefix)?)
}

fn workspace_of(op: &OperationLog) -> Result<String> {
    match &op.undo {
        Some(Undo::Promote { workspace, .. } | Undo::Sync { workspace, .. }) => {
            Ok(workspace.name.clone())
        }
        Some(Undo::Create { name, .. }) => Ok(name.clone()),
        _ => anyhow::bail!("operation {} ({}) wrote no files", op.id, op.operation),
    }
}

/// Take back the operation `prefix` (`revert --op`): a project merge, a `merge --out` or a sync.
pub fn revert_op(engine: &Engine, prefix: &str, check: Option<&Check>) -> Result<MergeReport> {
    let _turn = engine.merge_turn()?;
    let op = engine.operation(prefix)?;
    let name = workspace_of(&op)?;
    take_back(engine, op, &name, check)
}

/// Take back `op`, which wrote to or merged the workspace `name`.
fn take_back(
    engine: &Engine,
    op: OperationLog,
    name: &str,
    check: Option<&Check>,
) -> Result<MergeReport> {
    match op.undo {
        Some(Undo::Promote {
            written, deleted, ..
        }) => {
            let touched: Vec<String> = written.into_keys().chain(deleted).collect();
            revert_merge(engine, op.id, name, &touched, check)
        }
        Some(Undo::Create {
            merged: Some(_), ..
        }) => {
            let dir = engine.undo_dir(op.id);
            let mut touched = snapshot::compute(&dir.join("merged"))?;
            // What the merge deleted is only among the files it found.
            touched.extend(snapshot::compute(&dir.join("root"))?);
            let ws = engine.find(name)?;
            in_place(engine, op.id, &ws, touched.into_keys().collect(), "root")
        }
        Some(Undo::Sync {
            workspace,
            paths,
            baseline,
            ..
        }) => {
            let ws = engine.find(name)?;
            anyhow::ensure!(
                ws.id == workspace.id,
                "that sync was of an earlier workspace named '{}'",
                workspace.name
            );
            cow::refuse_own_links(Path::new(&ws.path))?;
            let report = in_place(engine, op.id, &ws, paths, "ws")?;
            // The baseline goes back too, or the next merge would write the old files over the project.
            engine.restore_baseline(op.id, &ws, &report.written, &baseline)?;
            Ok(report)
        }
        _ => anyhow::bail!("operation {} ({}) wrote no files", op.id, op.operation),
    }
}

/// Revert `paths` in `ws`: base is what operation `id` wrote, ours the workspace
/// now, theirs what it found, in the folder `found` of its undo data. Changes nothing if a
/// path overlaps.
fn in_place(
    engine: &Engine,
    id: Uuid,
    ws: &Workspace,
    paths: Vec<String>,
    found: &str,
) -> Result<MergeReport> {
    check_unfrozen(ws)?;
    engine.check_idle(ws)?;
    let undo = engine.undo_dir(id);
    let stage = undo.join("stage");
    let _ = fs::remove_dir_all(&stage);
    let overlaps = merge_in_place(Path::new(&ws.path), &undo, found, &paths, &stage);
    let _ = fs::remove_dir_all(&stage);
    let overlaps = overlaps?;
    anyhow::ensure!(
        overlaps.is_empty(),
        "cannot revert in '{}': {} changed since; nothing was changed",
        ws.name,
        overlaps.join(", ")
    );
    Ok(MergeReport {
        written: paths,
        ..MergeReport::new(MergeKind::Promotion)
    })
}

/// Merge `rels` into `dir`. Returns the paths that overlap, and then writes nothing.
fn merge_in_place(
    dir: &Path,
    undo: &Path,
    found: &str,
    rels: &[String],
    stage: &Path,
) -> Result<Vec<String>> {
    let (base, theirs) = (undo.join("merged"), undo.join(found));
    let mut overlaps = Vec::new();
    let mut staged = Staged {
        dir: stage.to_path_buf(),
        ..Staged::default()
    };
    // Engine files (the sync conflict list) are never project content.
    for rel in rels.iter().filter(|r| !cow::is_reserved(Path::new(r))) {
        let versions = Versions {
            base: Blob::read(&base, rel)?,
            ours: Blob::read(dir, rel)?,
            theirs: Blob::read(&theirs, rel)?,
        };
        let labels = Labels {
            ours: "workspace",
            theirs: "before",
        };
        match versions.merge(labels, String::new()) {
            Decision::Write(content) => {
                content.write(stage, rel)?;
                staged.writes.push(rel.clone());
            }
            Decision::Delete => staged.deletes.push(rel.clone()),
            Decision::Conflict { .. } => overlaps.push(rel.clone()),
        }
    }
    if overlaps.is_empty() {
        staged.apply(dir)?;
    }
    Ok(overlaps)
}

/// The name of a revert copy: `revert-<task>`, then `-2`, `-3`… while taken.
fn copy_name(engine: &Engine, task: &str) -> Result<String> {
    let taken: Vec<String> = engine
        .db()
        .workspaces()?
        .into_iter()
        .filter(|w| w.status == crate::storage::models::WorkspaceStatus::Active)
        .map(|w| w.name)
        .collect();
    let base = format!("revert-{task:.50}");
    // One more number than there are names, so one is free.
    let numbered = (2..taken.len() + 3).map(|n| format!("{base}-{n}"));
    std::iter::once(base.clone())
        .chain(numbered)
        .find(|name| !taken.contains(name))
        .context("no free name for the revert")
}

/// Take back merge `id` of `name` with a new merge into the project.
fn revert_merge(
    engine: &Engine,
    id: Uuid,
    name: &str,
    touched: &[String],
    check: Option<&Check>,
) -> Result<MergeReport> {
    let merged_dir = engine.undo_dir(id).join("merged");
    anyhow::ensure!(
        merged_dir.exists(),
        "that merge kept no merged files; revert is not possible"
    );
    let backup = engine.undo_dir(id).join("root");
    let copy = copy_name(engine, name)?;
    let details = Details {
        internal: true,
        bare: true,
        ..Details::default()
    };
    let ws = engine.create_unrecorded(&copy, None, &details, |path| {
        three_way_inputs(path, &backup, &merged_dir, touched)
    })?;
    // The merge below can take long, and other commands remove copies that look dead.
    let _alive = Heartbeat::new(Path::new(&ws.path)).start_refresher();
    let merged = match merge_held(engine, &ws, Mode::Apply(check)) {
        Ok(report) if !report.conflicts.is_empty() => {
            // Listed from now on, so that `shadow conflicts`, `resolve` and `merge` can name it.
            engine.db().put_workspace(&Workspace {
                internal: false,
                ..ws
            })?;
            return Ok(MergeReport {
                conflict_workspace: Some(copy),
                ..report
            });
        }
        merged => merged,
    };
    // Without its copy, a conflict would be listed forever and could not be resolved.
    if merged.as_ref().is_ok_and(|report| !report.clean) {
        abort(engine, &ws.name)?;
    }
    // Removed on every path, like a check copy; a merged copy was already set aside.
    let removed = match Path::new(&ws.path).exists() {
        true => engine.discard(&ws),
        false => Ok(()),
    };
    let report = merged?;
    removed?;
    if report.clean
        && let Some(task) = engine.merged_record(name).ok().flatten()
    {
        engine.log_event("reverted", &task, None, "took back its last merge");
    }
    Ok(report)
}

/// Set up the revert copy at `path`: its files are those from before the merge, its
/// baseline the ones the merge wrote.
fn three_way_inputs(path: &Path, backup: &Path, merged: &Path, touched: &[String]) -> Result<()> {
    let mut base = snapshot::recorded_baseline(path)?;
    let base_dir = path.join(BASELINE_DIR);
    // Remove first: `Foo` and `foo` are one file on Windows, and the add must survive.
    for rel in touched {
        remove_entry(path, rel)?;
        remove_entry(&base_dir, rel)?;
        base.remove(rel);
    }
    for rel in touched {
        if merger::occupied(backup, rel) {
            snapshot::copy_path(backup, path, rel)
                .with_context(|| format!("copying '{rel}' back"))?;
        }
        if merger::occupied(merged, rel) {
            snapshot::copy_path(merged, &base_dir, rel)
                .with_context(|| format!("saving the base of '{rel}'"))?;
            let entry = snapshot::entry(&base_dir.join(snapshot::rel_path(rel)), rel)?
                .with_context(|| format!("the base of '{rel}' vanished"))?;
            base.insert(rel.clone(), entry);
        }
    }
    snapshot::write_baseline(path, &base)
}
