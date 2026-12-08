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
//! Decisions are evaluated in parallel (one task per changed path).

use rayon::prelude::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::co_w::cow;
use crate::engine::snapshot::{self, Blob, FileEntry, Kind, Manifest, sha256};
use crate::engine::workspace::Engine;
use crate::merger::diff3::{self, ConflictHunk, MergeOutcome};
use crate::merger::merger;
use crate::storage::models::{OperationLog, Undo, Workspace};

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
    Write(String, Blob),
    Delete(String),
    /// Path, hunks, content to stage, fingerprint.
    Conflict(String, Vec<ConflictHunk>, Option<Blob>, String),
}

/// Identify a conflict by its path and the content hashes of its three inputs.
///
/// A saved resolution only applies to the inputs it was made for: if any side
/// changes afterwards, the fingerprint differs and the conflict is raised anew.
fn fingerprint(
    path: &str,
    base: Option<&FileEntry>,
    ours: Option<&FileEntry>,
    theirs: Option<&FileEntry>,
) -> String {
    let id = |entry: Option<&FileEntry>| entry.map(|e| (e.hash.clone(), e.kind));
    let inputs = (id(base), id(ours), id(theirs));
    sha256(format!("{path}\0{inputs:?}").as_bytes())
}

/// The side that changed relative to `base`, or `None` if both did, differently.
fn pick<T: PartialEq>(base: T, ours: T, theirs: T) -> Option<T> {
    if ours == theirs || base == theirs {
        Some(ours)
    } else if base == ours {
        Some(theirs)
    } else {
        None
    }
}

fn has_conflict_markers(bytes: &[u8]) -> bool {
    bytes
        .split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"<<<<<<< ") || line.starts_with(b">>>>>>> "))
}

/// Three-way merge of a single path.
fn merge_path(
    path: &str,
    base: Option<Blob>,
    ours: Option<Blob>,
    theirs: Option<Blob>,
    ours_label: &str,
    theirs_label: &str,
    id: String,
) -> Decision {
    // An existing project file keeps its own permissions, e.g. a private 0600.
    let mode = theirs.as_ref().or(ours.as_ref()).map_or(0o644, |b| b.mode);
    let with_mode = |kind: Kind, bytes: Vec<u8>| Blob {
        kind,
        bytes,
        mode: match kind {
            Kind::Executable => mode | ((mode & 0o444) >> 2),
            _ => mode & !0o111,
        },
    };

    if let Some(choice) = pick(&base, &ours, &theirs) {
        return match choice {
            Some(b) => Decision::Write(path.to_string(), with_mode(b.kind, b.bytes.clone())),
            None => Decision::Delete(path.to_string()),
        };
    }

    // Both sides changed it, differently. Plain files can still be combined:
    // the executable bit and the content are merged separately.
    if let (Some(b), Some(o), Some(t)) = (&base, &ours, &theirs)
        && [b, o, t].iter().all(|blob| blob.kind != Kind::Symlink)
    {
        let kind = pick(b.kind, o.kind, t.kind).unwrap_or(o.kind);
        if let Some(bytes) = pick(&b.bytes, &o.bytes, &t.bytes) {
            return Decision::Write(path.to_string(), with_mode(kind, bytes.clone()));
        }
        if let (Some(bs), Some(os), Some(ts)) = (
            diff3::as_text(&b.bytes),
            diff3::as_text(&o.bytes),
            diff3::as_text(&t.bytes),
        ) {
            let (bl, ol, tl) = (
                diff3::split_lines(bs),
                diff3::split_lines(os),
                diff3::split_lines(ts),
            );
            return match diff3::merge_lines(&bl, &ol, &tl, ours_label, theirs_label) {
                MergeOutcome::Clean(lines) => Decision::Write(
                    path.to_string(),
                    with_mode(kind, diff3::join_lines(&lines).into_bytes()),
                ),
                MergeOutcome::Conflicted { lines, conflicts } => Decision::Conflict(
                    path.to_string(),
                    conflicts,
                    Some(with_mode(kind, diff3::join_lines(&lines).into_bytes())),
                    id,
                ),
            };
        }
    }

    // Nothing to combine line by line: keep our version for inspection.
    Decision::Conflict(path.to_string(), binary_hunks(), ours, id)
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
        // The project may have stopped tracking a folder since.
        .filter(|path| !cow::in_generated(engine.root(), path))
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
            // Paths the manifests do not list count as absent even if something
            // is there, such as a link out of the project.
            let read = |dir: &Path, entry: Option<&FileEntry>| match entry {
                Some(_) => Blob::read(dir, &path),
                None => Ok(None),
            };
            let (be, oe) = (base.get(&path), ours.get(&path));
            let b = read(&base_dir, be)?;
            let o = read(ours_dir, oe)?;
            let (t, te, theirs_label) = match prior.get(&path) {
                Some(Decision::Write(_, blob)) => {
                    let entry = FileEntry {
                        size: blob.bytes.len() as u64,
                        hash: sha256(&blob.bytes),
                        kind: blob.kind,
                    };
                    (Some(blob.clone()), Some(entry), prior_label)
                }
                Some(_) => (None, None, prior_label),
                None => {
                    let entry = root.get(&path);
                    (read(engine.root(), entry)?, entry.cloned(), "root")
                }
            };
            let id = fingerprint(&path, be, oe, te.as_ref());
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
        if let Some(blob) = Blob::read(engine.staging_dir(), &c.path)?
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
fn apply_saved_edit(
    engine: &Engine,
    decision: Decision,
    used: &mut Vec<String>,
) -> Result<Decision> {
    let Decision::Conflict(path, hunks, staged, fp) = decision else {
        return Ok(decision);
    };
    let saved = Blob::read(&engine.resolutions_dir().join(&fp), &path)?;
    Ok(match saved {
        Some(saved) if has_conflict_markers(&saved.bytes) => {
            Decision::Conflict(path, hunks, Some(saved), fp)
        }
        Some(saved) => {
            used.push(fp);
            Decision::Write(path, saved)
        }
        None => Decision::Conflict(path, hunks, staged, fp),
    })
}

/// Promotion merge: squash a workspace's HEAD into the project root.
pub fn promote(engine: &Engine, name: &str) -> Result<MergeReport> {
    let ws = engine.find(name)?;
    save_staged_edits(engine)?;

    let root = engine.root_manifest()?;
    let mut used = Vec::new();
    let decisions = merge_onto(engine, &ws, &root, BTreeMap::new(), "root", &mut used)?;

    finalize(
        engine,
        MergeKind::Promotion,
        &decisions,
        &[&ws],
        "root",
        None,
        &used,
    )
}

/// Shared finalisation: either abort with markers + JSON, or apply atomically.
fn finalize(
    engine: &Engine,
    kind: MergeKind,
    decisions: &BTreeMap<String, Decision>,
    sources: &[&Workspace],
    target_label: &str,
    output_workspace: Option<&str>,
    used_resolutions: &[String],
) -> Result<MergeReport> {
    let staging = engine.reset_staging()?;
    let op = uuid::Uuid::new_v4();
    let names: Vec<String> = sources.iter().map(|w| w.name.clone()).collect();

    let mut conflicts: Vec<FileConflict> = Vec::new();
    for d in decisions.values() {
        if let Decision::Conflict(path, hunks, staged, fingerprint) = d {
            let staged_path = staging.join(path);
            if let Some(blob) = staged {
                blob.write(&staging, path)?;
            }
            conflicts.push(FileConflict {
                path: path.clone(),
                staged_path,
                hunks: hunks.clone(),
                fingerprint: fingerprint.clone(),
                staged_hash: staged.as_ref().map(|blob| sha256(&blob.bytes)),
            });
        }
    }

    if !conflicts.is_empty() {
        // Keep the target pristine. Persist machine-readable conflicts and
        // leave marker-bearing files in staging for IDE/agent resolution.
        let json_path = engine.conflicts_json_path();
        write_conflicts_json(&json_path, kind, &names, target_label, &conflicts)?;
        engine.db().put_operation(&OperationLog {
            id: op,
            operation: format!("{}-conflict", kind.as_str()),
            timestamp: chrono::Utc::now(),
            details: Some(format!(
                "{} conflict(s) in {}",
                conflicts.len(),
                names.join(", ")
            )),
            undo: None,
        })?;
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
            Decision::Write(path, blob) => {
                blob.write(&staging, path)?;
                write_paths.push(path.clone());
            }
            Decision::Delete(path) => delete_paths.push(path.clone()),
            Decision::Conflict(..) => unreachable!("conflicts handled above"),
        }
    }

    merger::check(engine.root(), &write_paths, &delete_paths)?;
    let undo = match kind {
        MergeKind::Promotion => {
            engine.promote_staged(op, sources[0], &write_paths, &delete_paths)?
        }
        MergeKind::Integration => {
            let out_name = output_workspace
                .ok_or_else(|| anyhow::anyhow!("integration merge requires --out"))?;
            let out = engine.create(out_name, None)?;
            merger::apply(&staging, Path::new(&out.path), &write_paths, &delete_paths)?;
            Undo::Create { name: out.name }
        }
    };
    let details = format!(
        "merged {} into {target_label}: {} written, {} deleted",
        names.join(", "),
        write_paths.len(),
        delete_paths.len()
    );
    engine.record(op, &format!("{}-merge", kind.as_str()), details, Some(undo))?;

    // The merge is in place, so its resolutions are spent, and the manifest
    // describes staged files that no longer exist.
    for fingerprint in used_resolutions {
        let _ = std::fs::remove_dir_all(engine.resolutions_dir().join(fingerprint));
    }
    let _ = std::fs::remove_file(engine.conflicts_json_path());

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
        &[&ws1, &ws2],
        out,
        Some(out),
        &used,
    )
}
