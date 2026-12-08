// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Abhiruk Perera

//! Merge orchestration for both merge modes.
//!
//! * **Promotion** (`shadow merge <ws>`): squash the workspace HEAD state into
//!   the project root, staged in `.shadow/staging/` and applied atomically.
//! * **Integration** (`shadow merge <a> <b> --out <new>`): combine the HEAD
//!   states of two finished workspaces into a brand-new CoW workspace without
//!   mutating the sources.
//!
//! Both paths run a line-level diff3 merge. Non-overlapping changes are merged
//! automatically; overlapping changes abort the merge, keep the target pristine
//! and are delivered either to a TTY or as a machine-readable
//! `.shadow/conflicts.json` manifest.
//!
//! Edits made to the staged conflict files are picked up by the next merge
//! (see [`save_staged_edits`]), so resolving them there and retrying works.
//!
//! Decisions are evaluated in parallel (one task per changed path) and files
//! whose content is provably identical on both sides (via the manifests'
//! hashes) are read from disk at most once.

use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::engine::snapshot::{self, Manifest};
use crate::engine::workspace::Engine;
use crate::merger::diff3::{self, ConflictHunk, MergeOutcome};
use crate::merger::merger;
use crate::storage::models::{OperationLog, Workspace};

/// Which flavour of merge is being performed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeKind {
    Promotion,
    Integration,
}

impl MergeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MergeKind::Promotion => "promotion",
            MergeKind::Integration => "integration",
        }
    }
}

/// A conflict in a single file, with the staged path containing markers.
#[derive(Debug, Clone)]
pub struct FileConflict {
    pub path: String,
    pub staged_path: PathBuf,
    pub hunks: Vec<ConflictHunk>,
    /// Identifies the exact inputs that conflicted; see [`fingerprint`].
    fingerprint: String,
    /// Hash of the staged file as written, `None` when nothing was staged.
    staged_hash: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MergeReport {
    pub kind: MergeKind,
    pub clean: bool,
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub conflicts: Vec<FileConflict>,
    /// Name of the newly created workspace (integration merges only).
    pub output_workspace: Option<String>,
    /// Path of the generated `conflicts.json` when the merge conflicted.
    pub conflicts_json: Option<PathBuf>,
}

impl MergeReport {
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }
}

/// What to do with a single path.
enum Decision {
    Write(String, Vec<u8>),
    Delete(String),
    /// Path, hunks, content to stage, fingerprint.
    Conflict(String, Vec<ConflictHunk>, Option<Vec<u8>>, String),
}

/// Following a symlink here would let a crafted workspace promote arbitrary
/// files (say `/etc/passwd`) into the project root, so links count as missing.
fn read_opt(dir: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let path = dir.join(rel);
    match std::fs::symlink_metadata(&path) {
        Ok(md) if md.file_type().is_file() => Ok(Some(std::fs::read(path)?)),
        _ => Ok(None),
    }
}

/// Identify a conflict by its path and the content hashes of its three inputs.
///
/// A saved resolution only applies to the inputs it was made for: if any side
/// changes afterwards, the fingerprint differs and the conflict is raised anew.
fn fingerprint(path: &str, base: Option<&str>, ours: Option<&str>, theirs: Option<&str>) -> String {
    sha256(format!("{path}\0{base:?}\0{ours:?}\0{theirs:?}").as_bytes())
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn has_conflict_markers(bytes: &[u8]) -> bool {
    bytes
        .split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"<<<<<<< ") || line.starts_with(b">>>>>>> "))
}

/// Three-way merge of a single path's contents.
///
/// Inputs are owned so that the chosen result bytes are *moved* into the
/// decision instead of being copied again.
fn merge_path(
    path: &str,
    base: Option<Vec<u8>>,
    ours: Option<Vec<u8>>,
    theirs: Option<Vec<u8>>,
    ours_label: &str,
    theirs_label: &str,
    id: String,
) -> Decision {
    match ours {
        None => {
            match (base, theirs) {
                // Both removed, or ours removed and theirs unchanged.
                (_, None) => Decision::Delete(path.to_string()),
                (None, Some(t)) => {
                    // Added on theirs side only.
                    Decision::Write(path.to_string(), t)
                }
                (Some(b), Some(t)) if b == t => Decision::Delete(path.to_string()),
                // Deleted on our side but modified on theirs.
                _ => Decision::Conflict(path.to_string(), binary_hunks(), None, id),
            }
        }
        Some(o) => {
            if let Some(t) = theirs {
                if o == t {
                    return Decision::Write(path.to_string(), o);
                }
                if base.as_deref() == Some(o.as_slice()) {
                    // We did not change it; take theirs.
                    return Decision::Write(path.to_string(), t);
                }
                if base.as_deref() == Some(t.as_slice()) {
                    // They did not change it; take ours.
                    return Decision::Write(path.to_string(), o);
                }

                // Both changed differently: attempt a line merge for text.
                let text_mergeable = diff3::is_text(&o)
                    && diff3::is_text(&t)
                    && base.as_deref().map(diff3::is_text).unwrap_or(false);
                if text_mergeable {
                    // SAFETY-equivalent: `is_text` above proved all three
                    // buffers are valid UTF-8.
                    let b = base.as_deref().unwrap_or(&[]);
                    if let (Ok(bs), Ok(os), Ok(ts)) = (
                        std::str::from_utf8(b),
                        std::str::from_utf8(&o),
                        std::str::from_utf8(&t),
                    ) {
                        let base_lines = diff3::split_lines(bs);
                        let ours_lines = diff3::split_lines(os);
                        let theirs_lines = diff3::split_lines(ts);
                        match diff3::merge_lines(
                            &base_lines,
                            &ours_lines,
                            &theirs_lines,
                            ours_label,
                            theirs_label,
                        ) {
                            MergeOutcome::Clean(lines) => {
                                return Decision::Write(
                                    path.to_string(),
                                    diff3::join_lines(&lines).into_bytes(),
                                );
                            }
                            MergeOutcome::Conflicted { lines, conflicts } => {
                                return Decision::Conflict(
                                    path.to_string(),
                                    conflicts,
                                    Some(diff3::join_lines(&lines).into_bytes()),
                                    id,
                                );
                            }
                        }
                    }
                }

                // Binary (or non-UTF-8) conflict: keep our bytes for inspection.
                Decision::Conflict(path.to_string(), binary_hunks(), Some(o), id)
            } else if base.as_deref() == Some(o.as_slice()) {
                // We did not change it and theirs deleted it: propagate delete.
                Decision::Delete(path.to_string())
            } else if base.is_none() {
                // Added only on our side.
                Decision::Write(path.to_string(), o)
            } else {
                // Theirs deleted but we modified it.
                Decision::Conflict(path.to_string(), binary_hunks(), Some(o), id)
            }
        }
    }
}

fn binary_hunks() -> Vec<ConflictHunk> {
    vec![ConflictHunk {
        base_start: 1,
        base_end: 1,
        ours_start: 1,
        ours_end: 1,
        theirs_start: 1,
        theirs_end: 1,
        base_snippet: String::new(),
        ours_snippet: "<binary or non-text content>".into(),
        theirs_snippet: "<binary or non-text content>".into(),
    }]
}

/// Merge everything `ws` changed since its own baseline onto the project root.
///
/// `prior` (with the label of the workspace it came from) holds decisions
/// already taken for an earlier workspace; they stand in for the root's copy of
/// those paths. The result contains `prior` plus this workspace's decisions.
///
/// Paths changed only in the root are skipped entirely: the outcome would write
/// the root's own bytes back over itself. This keeps the cost proportional to
/// the workspace's changes.
///
/// Content hashes from the manifests are used to avoid reading a file from
/// multiple directories when its bytes are provably identical.
fn merge_onto(
    engine: &Engine,
    ws: &Workspace,
    root: &Manifest,
    mut prior: BTreeMap<String, Decision>,
    prior_label: &str,
    used: &mut Vec<String>,
) -> Result<BTreeMap<String, Decision>> {
    let base_dir = engine.baseline_dir(ws);
    let ours_dir = Path::new(&ws.path);
    let base = engine.baseline(ws)?;
    let ours = engine.workspace_manifest(ws)?;
    let paths: Vec<String> = snapshot::diff(&base, &ours)
        .into_iter()
        .map(|c| c.path)
        .collect();

    // Baseline manifests are plain files, so treat every key as hostile
    // before it touches the filesystem.
    for p in &paths {
        merger::sanitize_rel(p)?;
    }

    let merged = paths
        .into_par_iter()
        // An unresolved conflict has no content to merge onto yet.
        .filter(|path| !matches!(prior.get(path), Some(Decision::Conflict(..))))
        .map(|path| {
            let bh = base.get(&path).map(|e| e.hash.as_str());
            let oh = ours.get(&path).map(|e| e.hash.as_str());
            let th = root.get(&path).map(|e| e.hash.as_str());

            let b = read_opt(&base_dir, &path)?;
            // Same hash on both sides ⇒ same bytes: read once, reuse.
            let o = if oh == bh {
                b.clone()
            } else {
                read_opt(ours_dir, &path)?
            };
            let (t, theirs_hash, theirs_label) = match prior.get(&path) {
                Some(Decision::Write(_, bytes)) => {
                    (Some(bytes.clone()), Some(sha256(bytes)), prior_label)
                }
                Some(_) => (None, None, prior_label),
                None if th == bh => (b.clone(), th.map(String::from), "root"),
                None => (
                    read_opt(engine.root(), &path)?,
                    th.map(String::from),
                    "root",
                ),
            };
            let id = fingerprint(&path, bh, oh, theirs_hash.as_deref());
            let decision = merge_path(&path, b, o, t, &ws.name, theirs_label, id);
            Ok((path, decision))
        })
        .collect::<Result<Vec<_>>>()?;

    for (path, decision) in merged {
        prior.insert(path, apply_saved_edit(engine, decision, used)?);
    }
    Ok(prior)
}

/// Keep the edits a user or agent made to the staged conflict files.
///
/// Staging is wiped by every merge, so this must run first. Each edited file is
/// stored under its conflict's fingerprint. A missing file is not an edit:
/// clearing out staging must never delete anything from the project.
fn save_staged_edits(engine: &Engine) -> Result<()> {
    let json_path = engine.conflicts_json_path();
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
        if c.fingerprint.len() != 64 || !c.fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if let Some(bytes) = read_opt(engine.staging_dir(), &c.path)?
            && Some(sha256(&bytes)) != c.staged_hash
        {
            write_into(&engine.resolutions_dir(), &c.fingerprint, &bytes)?;
        }
    }
    Ok(())
}

/// Replace a conflict with the user's saved edit of it, if there is one.
///
/// An edit that still contains conflict markers is unfinished: it stays a
/// conflict, but is staged again as the user left it.
fn apply_saved_edit(
    engine: &Engine,
    decision: Decision,
    used: &mut Vec<String>,
) -> Result<Decision> {
    let Decision::Conflict(path, hunks, staged, fp) = decision else {
        return Ok(decision);
    };
    Ok(match read_opt(&engine.resolutions_dir(), &fp)? {
        Some(saved) if has_conflict_markers(&saved) => {
            Decision::Conflict(path, hunks, Some(saved), fp)
        }
        Some(saved) => {
            used.push(fp);
            Decision::Write(path, saved)
        }
        None => Decision::Conflict(path, hunks, staged, fp),
    })
}

fn write_into(dir: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let target = dir.join(rel);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&target, bytes)?;
    Ok(())
}

fn remove_from(dir: &Path, rel: &str) {
    let target = dir.join(rel);
    if target.exists() {
        let _ = std::fs::remove_file(target);
    }
}

/// Promotion merge: squash a workspace's HEAD into the project root.
pub fn promote(engine: &Engine, name: &str) -> Result<MergeReport> {
    let ws = engine.find(name)?;
    save_staged_edits(engine)?;

    let root = engine.root_manifest()?;
    let mut used = Vec::new();
    let decisions = merge_onto(engine, &ws, &root, BTreeMap::new(), "root", &mut used)?;

    let report = finalize(
        engine,
        MergeKind::Promotion,
        &decisions,
        &[name.to_string()],
        "root",
        None,
        &used,
    )?;

    // A fully promoted workspace is consumed: directory reclaimed, record
    // kept and flagged `Merged` so `shadow status` reports the history.
    if report.clean {
        engine.finalize_merged(&ws)?;
    }
    Ok(report)
}

/// Shared finalisation: either abort with markers + JSON, or apply atomically.
fn finalize(
    engine: &Engine,
    kind: MergeKind,
    decisions: &BTreeMap<String, Decision>,
    sources: &[String],
    target_label: &str,
    output_workspace: Option<&str>,
    used_resolutions: &[String],
) -> Result<MergeReport> {
    let staging = engine.reset_staging()?;

    let mut conflicts: Vec<FileConflict> = Vec::new();
    for d in decisions.values() {
        if let Decision::Conflict(path, hunks, staged, fingerprint) = d {
            let staged_path = staging.join(path);
            if let Some(bytes) = staged {
                write_into(&staging, path, bytes)?;
            }
            conflicts.push(FileConflict {
                path: path.clone(),
                staged_path,
                hunks: hunks.clone(),
                fingerprint: fingerprint.clone(),
                staged_hash: staged.as_deref().map(sha256),
            });
        }
    }

    if !conflicts.is_empty() {
        // Keep the target pristine. Persist machine-readable conflicts and
        // leave marker-bearing files in staging for IDE/agent resolution.
        let json_path = engine.conflicts_json_path();
        write_conflicts_json(&json_path, kind, sources, target_label, &conflicts)?;
        let op = OperationLog {
            id: uuid::Uuid::new_v4(),
            operation: format!("{}-conflict", kind.as_str()),
            timestamp: chrono::Utc::now(),
            details: Some(format!(
                "{} conflict(s) in {}",
                conflicts.len(),
                sources.join(", ")
            )),
        };
        engine.db().put_operation(&op)?;
        return Ok(MergeReport {
            kind,
            clean: false,
            written: Vec::new(),
            deleted: Vec::new(),
            conflicts,
            output_workspace: None,
            conflicts_json: Some(json_path),
        });
    }

    // Clean merge: stage writes then apply.
    let mut write_paths = Vec::new();
    let mut delete_paths = Vec::new();
    for d in decisions.values() {
        match d {
            Decision::Write(path, bytes) => {
                write_into(&staging, path, bytes)?;
                write_paths.push(path.clone());
            }
            Decision::Delete(path) => delete_paths.push(path.clone()),
            Decision::Conflict(..) => unreachable!("conflicts handled above"),
        }
    }

    match kind {
        MergeKind::Promotion => {
            merger::apply_paths(&staging, engine.root(), &write_paths)?;
            for rel in &delete_paths {
                remove_from(engine.root(), rel);
            }
        }
        MergeKind::Integration => {
            let out_name = output_workspace
                .ok_or_else(|| anyhow::anyhow!("integration merge requires --out"))?;
            let out = engine.create(out_name, None)?;
            let out_dir = PathBuf::from(&out.path);
            // Staging and the workspaces dir share a filesystem: copy bytes
            // with the kernel instead of round-tripping through this process.
            for path in &write_paths {
                let staged = staging.join(path);
                let target = out_dir.join(path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&staged, &target)?;
            }
            for rel in &delete_paths {
                remove_from(&out_dir, rel);
            }
        }
    }

    let op = OperationLog {
        id: uuid::Uuid::new_v4(),
        operation: format!("{}-merge", kind.as_str()),
        timestamp: chrono::Utc::now(),
        details: Some(format!(
            "{}: {} written, {} deleted",
            sources.join(", "),
            write_paths.len(),
            delete_paths.len()
        )),
    };
    engine.db().put_operation(&op)?;

    // The merge is in place, so its resolutions are spent, and the manifest
    // describes staged files that no longer exist.
    for fingerprint in used_resolutions {
        remove_from(&engine.resolutions_dir(), fingerprint);
    }
    remove_from(engine.root(), ".shadow/conflicts.json");

    Ok(MergeReport {
        kind,
        clean: true,
        written: write_paths,
        deleted: delete_paths,
        conflicts: Vec::new(),
        output_workspace: output_workspace.map(|s| s.to_string()),
        conflicts_json: None,
    })
}

/// Serialisable manifest written to `.shadow/conflicts.json`.
#[derive(Debug, Serialize, Deserialize)]
struct ConflictManifest {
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

fn write_conflicts_json(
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
    std::fs::write(path, serde_json::to_vec_pretty(&manifest)?)
        .with_context(|| format!("writing conflicts manifest to {}", path.display()))?;
    Ok(())
}

/// Integration merge: combine two workspaces into a new one.
///
/// The new workspace starts from the current root, so each source contributes
/// what it changed since its *own* baseline, exactly as promoting them one
/// after the other would. The sources may have been created at different times
/// and the root may have moved on since.
pub fn integrate(engine: &Engine, first: &str, second: &str, out: &str) -> Result<MergeReport> {
    let ws1 = engine.find(first)?;
    let ws2 = engine.find(second)?;

    save_staged_edits(engine)?;

    let root = engine.root_manifest()?;
    let mut used = Vec::new();
    // Second goes first so that conflicts read `<<<<<<< first` / `>>>>>>> second`.
    let decisions = merge_onto(engine, &ws2, &root, BTreeMap::new(), "root", &mut used)?;
    let decisions = merge_onto(engine, &ws1, &root, decisions, second, &mut used)?;

    finalize(
        engine,
        MergeKind::Integration,
        &decisions,
        &[first.to_string(), second.to_string()],
        out,
        Some(out),
        &used,
    )
}
