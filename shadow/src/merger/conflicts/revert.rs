// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Taking a merge back out of the project after others came on top of it.

use super::*;

/// Take back the latest merge of `name` with a new merge, so later work and undo still work.
pub fn revert(engine: &Engine, name: &str, check: Option<&Check>) -> Result<MergeReport> {
    crate::engine::workspace::validate_workspace_name(name)?;
    // The plans read the project, so they are made under the merge turn.
    let _turn = engine.merge_turn()?;
    match engine.latest_merge_of(name) {
        Ok((id, written, deleted)) => revert_merge(engine, id, name, &written, &deleted, check),
        Err(err) => {
            let id = engine.latest_integration_of(name).map_err(|_| err)?;
            let paths = merged_paths(engine, id)?;
            in_place(engine, id, name, &paths, Before::Root)
        }
    }
}

/// Take back the newest sync of `name` inside that workspace (`revert --sync`).
pub fn revert_sync(engine: &Engine, name: &str) -> Result<MergeReport> {
    crate::engine::workspace::validate_workspace_name(name)?;
    let _turn = engine.merge_turn()?;
    let (id, paths) = engine.latest_sync_of(&engine.find(name)?)?;
    in_place(engine, id, name, &paths, Before::Workspace)
}

/// The workspace an operation (by id or prefix) was about, for the lead check of `revert --op`.
pub fn op_workspace(engine: &Engine, prefix: &str) -> Result<String> {
    let op = engine.operation(prefix)?;
    match op.undo {
        Some(Undo::Promote { workspace, .. } | Undo::Sync { workspace, .. }) => Ok(workspace.name),
        Some(Undo::Create { name, .. }) => Ok(name),
        _ => anyhow::bail!("operation {} ({}) wrote no files", op.id, op.operation),
    }
}

/// Take back the operation `prefix` (`revert --op`): a project merge, a `merge --out` or a sync.
pub fn revert_op(engine: &Engine, prefix: &str, check: Option<&Check>) -> Result<MergeReport> {
    let _turn = engine.merge_turn()?;
    let op = engine.operation(prefix)?;
    match op.undo {
        Some(Undo::Promote {
            workspace,
            written,
            deleted,
            ..
        }) => revert_merge(engine, op.id, &workspace.name, &written, &deleted, check),
        Some(Undo::Sync {
            workspace, paths, ..
        }) => {
            anyhow::ensure!(
                engine.find(&workspace.name)?.id == workspace.id,
                "that sync was of an earlier workspace named '{}'",
                workspace.name
            );
            in_place(engine, op.id, &workspace.name, &paths, Before::Workspace)
        }
        Some(Undo::Create {
            name,
            merged: Some(_),
        }) => {
            let paths = merged_paths(engine, op.id)?;
            in_place(engine, op.id, &name, &paths, Before::Root)
        }
        _ => anyhow::bail!("operation {} ({}) wrote no files", op.id, op.operation),
    }
}

/// Where the files a merge or sync found before it are kept.
#[derive(Clone, Copy)]
enum Before {
    /// The workspace before a sync (`ws/` in the undo data).
    Workspace,
    /// The project before a `merge --out` (`root/`).
    Root,
}

/// The paths a merge or sync of `id` stored its merged files for.
fn merged_paths(engine: &Engine, id: Uuid) -> Result<Vec<String>> {
    Ok(snapshot::compute(&engine.undo_dir(id).join("merged"))?
        .into_keys()
        .collect())
}

/// Revert `paths` inside workspace `name` by a three-way merge: base is what the operation wrote,
/// theirs what it found before, ours the workspace now. Changes nothing when a path overlaps.
fn in_place(
    engine: &Engine,
    id: Uuid,
    name: &str,
    paths: &[String],
    before: Before,
) -> Result<MergeReport> {
    let ws = engine.find(name)?;
    check_unfrozen(&ws)?;
    engine.check_idle(&ws)?;
    let dir = engine.undo_dir(id);
    let theirs = dir.join(match before {
        Before::Workspace => "ws",
        Before::Root => "root",
    });
    let stage = dir.join("stage");
    let overlaps = merge_in_place(
        Path::new(&ws.path),
        &dir.join("merged"),
        &theirs,
        paths,
        &stage,
    );
    let _ = fs::remove_dir_all(&stage);
    let overlaps = overlaps?;
    anyhow::ensure!(
        overlaps.is_empty(),
        "cannot revert in '{name}': {} changed since; nothing was changed",
        overlaps.join(", ")
    );
    // The baseline goes back too, or the next merge would write the old files over the project.
    if matches!(before, Before::Workspace) {
        engine.restore_baseline(id, &ws, paths)?;
    }
    Ok(MergeReport {
        written: paths.to_vec(),
        ..MergeReport::new(MergeKind::Promotion)
    })
}

/// Three-way merge of `rels` into `dir`: returns the overlapping paths, and writes nothing if there are any.
fn merge_in_place(
    dir: &Path,
    base: &Path,
    theirs: &Path,
    rels: &[String],
    stage: &Path,
) -> Result<Vec<String>> {
    let (mut overlaps, mut writes, mut deletes) = (Vec::new(), Vec::new(), Vec::new());
    // Engine files (the sync conflict list) are never project content.
    for rel in rels.iter().filter(|r| !cow::is_reserved(Path::new(r))) {
        let (b, o, t) = (
            Blob::read(base, rel)?,
            Blob::read(dir, rel)?,
            Blob::read(theirs, rel)?,
        );
        match merge_path(
            rel,
            b,
            o,
            t,
            "workspace",
            "before",
            Uuid::new_v4().to_string(),
        ) {
            Decision::Write(path, content) => writes.push((path, content)),
            Decision::Delete(path) => deletes.push(path),
            Decision::Conflict(..) => overlaps.push(rel.clone()),
        }
    }
    if !overlaps.is_empty() {
        return Ok(overlaps);
    }
    let _ = fs::remove_dir_all(stage);
    let mut write_paths = Vec::new();
    for (path, content) in &writes {
        match content {
            Content::Bytes(blob) => blob.write(stage, path)?,
            Content::File { source, .. } => {
                cow::clone_entry(source, &stage.join(snapshot::rel_path(path)))?
            }
        }
        write_paths.push(path.clone());
    }
    merger::apply(stage, dir, &write_paths, &deletes)?;
    Ok(Vec::new())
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
    let base = format!("revert-{}", &task[..task.len().min(50)]);
    if !taken.contains(&base) {
        return Ok(base);
    }
    Ok((2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken.contains(c))
        .expect("an unused number"))
}

/// Take back merge `id` of `name` (its `written` and `deleted` files) with a new merge into the project.
fn revert_merge(
    engine: &Engine,
    id: Uuid,
    name: &str,
    written: &Manifest,
    deleted: &[String],
    check: Option<&Check>,
) -> Result<MergeReport> {
    let merged_dir = engine.undo_dir(id).join("merged");
    anyhow::ensure!(
        merged_dir.exists(),
        "that merge kept no merged files; revert is not possible"
    );
    let backup = engine.undo_dir(id).join("root");
    let touched: Vec<String> = written.keys().chain(deleted).cloned().collect();
    let copy = copy_name(engine, name)?;
    let details = crate::storage::models::Details {
        internal: true,
        bare: true,
        ..Details::default()
    };
    let ws = engine.create_unrecorded(&copy, None, &details, |path| {
        three_way_inputs(path, &backup, &merged_dir, &touched)
    })?;
    // The merge below can take long, and other commands remove copies that look dead.
    let _alive = Heartbeat::new(Path::new(&ws.path)).start_refresher();
    let merged = merge_held(engine, &ws, false, check);
    // A conflict of an old merge would be listed forever with no copy to resolve it in;
    // a three-way revert keeps its copy, so that `resolve` and `merge` can settle it.
    let keep = matches!(&merged, Ok(report) if !report.conflicts.is_empty());
    if !keep && matches!(&merged, Ok(report) if !report.clean) {
        abort(engine, &ws.name)?;
    }
    // Removed on every path, like a check copy; a merged copy was already set aside.
    let removed = match (keep, Path::new(&ws.path).exists()) {
        (false, true) => engine.discard(&ws),
        _ => Ok(()),
    };
    let mut report = merged?;
    removed?;
    if keep {
        // Listed from now on, so that `shadow conflicts`, `resolve` and `merge` can name it.
        let kept = Workspace {
            internal: false,
            ..ws.clone()
        };
        engine.db().put_workspace(&kept)?;
        report.conflict_workspace = Some(copy);
        return Ok(report);
    }
    if report.clean
        && let Some(task) = engine.merged_record(name).ok().flatten()
    {
        engine.log_event("reverted", &task, None, "took back its last merge");
    }
    Ok(report)
}

/// Make the revert copy at `path` a three-way input: its files are those from before the merge
/// (`backup`), and its baseline the files the merge wrote (`merged`).
fn three_way_inputs(path: &Path, backup: &Path, merged: &Path, touched: &[String]) -> Result<()> {
    let mut base = snapshot::recorded_baseline(path)?;
    let base_dir = path.join(BASELINE_DIR);
    // Remove all first: on Windows `Foo` and `foo` are one file, and an add must survive a later remove.
    for rel in touched {
        remove_entry(path, rel)?;
        remove_entry(&base_dir, rel)?;
        base.remove(rel);
    }
    for rel in touched {
        let rp = snapshot::rel_path(rel);
        if merger::occupied(backup, rel) {
            cow::clone_entry(&backup.join(&rp), &path.join(&rp))
                .with_context(|| format!("copying '{rel}' back"))?;
        }
        if merger::occupied(merged, rel) {
            cow::clone_entry(&merged.join(&rp), &base_dir.join(&rp))
                .with_context(|| format!("saving the base of '{rel}'"))?;
            let entry = snapshot::entry(&base_dir.join(&rp), rel)?
                .with_context(|| format!("the base of '{rel}' vanished"))?;
            base.insert(rel.clone(), entry);
        }
    }
    snapshot::write_baseline(path, &base)
}
