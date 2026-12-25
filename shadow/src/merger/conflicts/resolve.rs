// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The conflicts of a stopped merge: listing them, taking a side, giving up.

use super::*;

/// Serialisable manifest written to `.shadow/conflicts/<workspaces>.json`.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct ConflictManifest {
    kind: String,
    sources: Vec<String>,
    target: String,
    generated_at: String,
    conflicts: Vec<ConflictEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConflictEntry {
    path: String,
    staged_path: String,
    hunks: Vec<ConflictHunk>,
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    staged_hash: Option<String>,
}

pub(super) fn write_conflicts_json(
    path: &Path,
    kind: MergeKind,
    sources: &[String],
    target: &str,
    conflicts: &[FileConflict],
) -> Result<()> {
    let manifest = ConflictManifest {
        kind: kind.as_str().to_string(),
        sources: sources.to_vec(),
        target: target.to_string(),
        generated_at: chrono::Utc::now().to_rfc3339(),
        conflicts: conflicts
            .iter()
            .map(|c| ConflictEntry {
                path: c.path.clone(),
                staged_path: c.staged_path.to_string_lossy().to_string(),
                hunks: c.hunks.clone(),
                fingerprint: c.fingerprint.clone(),
                staged_hash: c.staged_hash.clone(),
            })
            .collect(),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::co_w::fs_utils::write_atomic(path, &serde_json::to_vec_pretty(&manifest)?)
        .with_context(|| format!("writing conflicts manifest to {}", path.display()))?;
    Ok(())
}

/// A conflict of a merge that has not been completed yet.
#[derive(Debug, Serialize)]
pub struct PendingConflict {
    /// `merge`, or `sync` for a workspace's sync conflict (then `merge` is the workspace).
    pub kind: String,
    pub merge: String,
    pub path: String,
    pub staged_path: String,
    /// The staged file no longer has conflict markers.
    pub resolved: bool,
}

/// A merge key is `<ws>`, or `<a>+<b>` for an integration.
fn check_key(key: &str) -> Result<()> {
    anyhow::ensure!(key.split('+').count() <= 2, "'{key}' is not a merge key");
    key.split('+')
        .try_for_each(crate::engine::workspace::validate_workspace_name)
}

fn read_manifest(engine: &Engine, key: &str) -> Result<Option<ConflictManifest>> {
    let path = engine.conflicts_json_path(key);
    if !path.exists() {
        return Ok(None);
    }
    let manifest = serde_json::from_slice(&fs::read(&path)?)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(Some(manifest))
}

/// Whether `bytes` has a marker line of any label, which the merge would also refuse.
pub(super) fn has_marker_line(bytes: &[u8]) -> bool {
    marker_line(bytes).is_some()
}

/// The number of the first marker line.
fn marker_line(bytes: &[u8]) -> Option<usize> {
    bytes
        .split(|b| *b == b'\n')
        .position(|l| l.starts_with(b"<<<<<<< ") || l.starts_with(b">>>>>>> "))
        .map(|i| i + 1)
}

/// Refuse `--take edited` while `file` is missing or still has a conflict marker.
pub(super) fn check_edited(file: &Path, path: &str) -> Result<()> {
    let bytes = fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    if let Some(n) = marker_line(&bytes) {
        anyhow::bail!(
            "'{path}' still has a conflict marker on line {n} of {}",
            file.display()
        );
    }
    Ok(())
}

/// The conflicts pending for merge `key`, or for every merge when it is `None`.
pub fn pending(engine: &Engine, key: Option<&str>) -> Result<Vec<PendingConflict>> {
    let keys: Vec<String> = match key {
        Some(key) => {
            check_key(key)?;
            vec![key.to_string()]
        }
        None => fs::read_dir(engine.root().join(".shadow/conflicts"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".json").map(str::to_string)
            })
            .collect(),
    };
    let mut rows = Vec::new();
    for ws in engine.list()? {
        if key.is_some_and(|k| k != ws.name) {
            continue;
        }
        for rel in sync_listing(&ws)? {
            let file = Path::new(&ws.path).join(snapshot::rel_path(&rel));
            rows.push(PendingConflict {
                kind: "sync".into(),
                merge: ws.name.clone(),
                resolved: fs::read(&file).is_ok_and(|b| !has_marker_line(&b)),
                staged_path: file.to_string_lossy().into_owned(),
                path: rel,
            });
        }
    }
    for key in keys {
        let Some(manifest) = read_manifest(engine, &key)? else {
            continue;
        };
        for c in manifest.conflicts {
            merger::sanitize_rel(&c.path)?;
            let staged = engine.staging_dir(&key).join(snapshot::rel_path(&c.path));
            rows.push(PendingConflict {
                kind: "merge".into(),
                merge: key.clone(),
                resolved: fs::read(&staged).is_ok_and(|b| !has_marker_line(&b)),
                staged_path: staged.to_string_lossy().into_owned(),
                path: c.path,
            });
        }
    }
    Ok(rows)
}

/// Make the staged file of a conflict the whole file of one side: `project` or a source workspace.
/// `edited` keeps the file as resolved by hand.
pub fn take_side(engine: &Engine, key: &str, path: &str, side: &str) -> Result<()> {
    check_key(key)?;
    if read_manifest(engine, key)?.is_none()
        && let Ok(ws) = engine.find(key)
        && sync_listing(&ws)?.iter().any(|p| p == path)
    {
        return take_sync_side(engine, &ws, path, side);
    }
    for part in key.split('+') {
        if let Ok(ws) = engine.find(part) {
            crate::engine::workspace::check_not_copy(&ws)?;
        }
    }
    merger::sanitize_rel(path)?;
    let manifest = read_manifest(engine, key)?
        .with_context(|| format!("no conflicts are pending for '{key}'"))?;
    anyhow::ensure!(
        manifest.conflicts.iter().any(|c| c.path == path),
        "'{path}' is not a conflict of the merge of '{key}'"
    );
    // A merge conflict is edited in staging, not in the workspace.
    if side == "edited" {
        let staged = engine.staging_dir(key).join(snapshot::rel_path(path));
        check_edited(&staged, path)?;
        // An untouched file is not saved, so the next merge would conflict again.
        let now = Blob::read(&engine.staging_dir(key), path)?.map(|b| sha256(&b.bytes));
        anyhow::ensure!(
            !manifest
                .conflicts
                .iter()
                .any(|c| c.path == path && c.staged_hash == now),
            "'{path}' was not edited; change {} or take a side by name",
            staged.display()
        );
        return Ok(());
    }
    anyhow::ensure!(
        side != "project" || manifest.kind != MergeKind::Integration.as_str(),
        "combining workspaces has no project side; take '{}'",
        manifest.sources.join("' or '")
    );
    let dir = if side == "project" {
        engine.root().to_path_buf()
    } else {
        anyhow::ensure!(
            manifest.sources.iter().any(|s| s == side),
            "'{side}' is not a source of the merge of '{key}' (sources: {})",
            manifest.sources.join(", ")
        );
        PathBuf::from(engine.find(side)?.path)
    };
    let blob = Blob::read(&dir, path)?.with_context(|| {
        format!(
            "'{side}' has no file '{path}' (it was deleted there); edit the staged file instead"
        )
    })?;
    // Saved here too: the next merge cannot tell a side that equals the staged file from no edit.
    for c in manifest.conflicts.iter().filter(|c| c.path == path) {
        if is_fingerprint(&c.fingerprint) {
            blob.write(&engine.resolutions_dir().join(&c.fingerprint), path)?;
        }
    }
    blob.write(&engine.staging_dir(key), path)
}

/// Forget merge `key`: its conflicts, staging and saved resolutions. Returns false when none were pending.
pub fn abort(engine: &Engine, key: &str) -> Result<bool> {
    check_key(key)?;
    let Some(manifest) = read_manifest(engine, key)? else {
        return Ok(false);
    };
    for c in &manifest.conflicts {
        if is_fingerprint(&c.fingerprint) {
            let _ = fs::remove_dir_all(engine.resolutions_dir().join(&c.fingerprint));
        }
    }
    let _ = fs::remove_dir_all(engine.staging_dir(key));
    fs::remove_file(engine.conflicts_json_path(key))?;
    Ok(true)
}

/// Keep the edits a user or agent made to the staged conflict files.
///
/// Staging is wiped by every merge, so this must run first. Each edited file is
/// stored under its conflict's fingerprint. A missing file is not an edit:
/// clearing out staging must never delete anything from the project.
pub(super) fn save_staged_edits(engine: &Engine, key: &str) -> Result<()> {
    let json_path = engine.conflicts_json_path(key);
    if !json_path.exists() {
        return Ok(());
    }
    let manifest: ConflictManifest = serde_json::from_slice(&std::fs::read(&json_path)?)
        .with_context(|| {
            format!(
                "cannot read {}; delete it to discard any staged conflict resolutions",
                json_path.display()
            )
        })?;
    for c in manifest.conflicts {
        // The manifest is a plain file: never trust it to name paths. An empty
        // fingerprint means an older version of shadow wrote it.
        merger::sanitize_rel(&c.path)?;
        if !is_fingerprint(&c.fingerprint) {
            continue;
        }
        if let Some(blob) = Blob::read(&engine.staging_dir(key), &c.path)?
            && Some(sha256(&blob.bytes)) != c.staged_hash
        {
            blob.write(&engine.resolutions_dir().join(&c.fingerprint), &c.path)?;
        }
    }
    Ok(())
}

/// Replace a conflict with the user's saved edit of it, if there is one.
///
/// An edit that still contains conflict markers is unfinished: it stays a
/// conflict, but is staged again as the user left it.
pub(super) fn apply_saved_edit(
    engine: &Engine,
    decision: Decision,
    ours_label: &str,
    theirs_label: &str,
    used: &mut Used,
) -> Result<Decision> {
    let Decision::Conflict(path, hunks, staged, fp) = decision else {
        return Ok(decision);
    };
    let saved = Blob::read(&engine.resolutions_dir().join(&fp), &path)?;
    Ok(match saved {
        Some(saved) if has_conflict_markers(&saved.bytes, ours_label, theirs_label) => {
            Decision::Conflict(path, hunks, Some(saved), fp)
        }
        Some(saved) => {
            used.resolutions.push(fp);
            Decision::Write(path, Content::Bytes(saved))
        }
        None => Decision::Conflict(path, hunks, staged, fp),
    })
}
