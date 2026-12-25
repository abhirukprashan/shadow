// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! The merge itself, into the project (promotion) or a new workspace (integration).
//!
//! 1. [`merge_onto`] decides per changed path: write, delete or conflict.
//! 2. [`Plan::finish`] stages the result, runs the check and applies it.
//!
//! On a conflict the target stays as it was. The files with markers wait in
//! `.shadow/staging`, and the next merge picks up what was edited there.

mod check;
mod decide;
mod resolve;
mod revert;
mod sync;

pub use check::*;
use decide::*;
pub use resolve::*;
pub use revert::*;
pub use sync::*;

use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::co_w::{cow, fs_utils};
use crate::engine::heartbeat::Heartbeat;
use crate::engine::snapshot::{self, Blob, FileEntry, Kind, Manifest, sha256};
use crate::engine::workspace::{BASELINE_DIR, Engine, check_unfrozen};
use crate::merger::diff3::{self, ConflictHunk, MergeOutcome};
use crate::merger::merger::{self, Staged};
use crate::storage::models::{Details, OperationLog, Undo, Workspace};
use crate::utils::fs::hash_file;

/// What a merge relied on, to be used up or re-checked when it is applied.
#[derive(Default)]
struct Used {
    /// Fingerprints of the saved resolutions that went into the merge.
    resolutions: Vec<String>,
    /// What the project root held at each path when the merge read it.
    root: BTreeMap<String, Option<FileEntry>>,
}

/// Whether a merge only says what it would do, or does it.
#[derive(Clone, Copy)]
pub enum Mode<'a> {
    Preview,
    /// The check must pass on the result first.
    Apply(Option<&'a Check<'a>>),
}

impl Mode<'_> {
    fn new(dry_run: bool) -> Self {
        match dry_run {
            true => Mode::Preview,
            false => Mode::Apply(None),
        }
    }

    fn applies(self) -> bool {
        matches!(self, Mode::Apply(_))
    }
}

/// The name of a merge, for its staging folder and conflicts manifest.
fn merge_key(sources: &[&Workspace]) -> String {
    let names: Vec<&str> = sources.iter().map(|w| w.name.as_str()).collect();
    names.join("+")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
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

#[derive(Debug, Clone, Serialize)]
pub struct FileConflict {
    pub path: String,
    pub staged_path: PathBuf,
    pub hunks: Vec<ConflictHunk>,
    /// Identifies the exact inputs that conflicted; see [`fingerprint`].
    #[serde(skip)]
    fingerprint: String,
    /// Hash of the staged file as written, `None` when nothing was staged.
    #[serde(skip)]
    staged_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MergeReport {
    pub kind: MergeKind,
    #[serde(rename = "merged")]
    pub clean: bool,
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub conflicts: Vec<FileConflict>,
    pub output_workspace: Option<String>,
    /// Path of the conflict manifest when the merge conflicted.
    pub conflicts_json: Option<PathBuf>,
    /// Nothing was changed: this is what the merge would do.
    #[serde(default)]
    pub dry_run: bool,
    /// The copy kept for a revert that conflicts; `shadow conflicts` and `merge` take it from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_workspace: Option<String>,
    /// The `--check` command's result, when one ran on this merge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckResult>,
}

impl MergeReport {
    /// A clean merge that wrote nothing: callers set what differs.
    fn new(kind: MergeKind) -> Self {
        Self {
            kind,
            clean: true,
            written: Vec::new(),
            deleted: Vec::new(),
            conflicts: Vec::new(),
            output_workspace: None,
            conflicts_json: None,
            dry_run: false,
            conflict_workspace: None,
            check: None,
        }
    }
}

/// What decides whether two sides hold the same file: its content hash and kind.
fn identity(entry: Option<&FileEntry>) -> Option<(&str, Kind)> {
    entry.map(|e| (e.hash.as_str(), e.kind))
}

/// Names a conflict by its path and three inputs, so that a saved resolution is not
/// used once one of them has changed.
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

/// Whether `bytes` still has the marker lines shadow wrote for these two labels.
fn has_conflict_markers(bytes: &[u8], ours_label: &str, theirs_label: &str) -> bool {
    let (start, end) = (
        format!("<<<<<<< {ours_label}"),
        format!(">>>>>>> {theirs_label}"),
    );
    bytes.split(|b| *b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line == start.as_bytes() || line == end.as_bytes()
    })
}

/// The project's rules leave out files that the workspace changed.
#[derive(Debug)]
pub struct LeftOut(String);

impl std::fmt::Display for LeftOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeftOut {}

/// What `ws` changed; an error if the project's rules leave some of it out, since
/// those edits would be lost with the workspace.
fn changed_paths(
    engine: &Engine,
    ws: &Workspace,
    base: &Manifest,
    ours: &Manifest,
) -> Result<Vec<String>> {
    let root = engine.root();
    let rules = cow::ignore_rules(root);
    let paths: Vec<String> = snapshot::diff(base, ours)
        .into_iter()
        .map(|c| c.path)
        .collect();
    let mut seen = Default::default();
    let named = paths.iter().map(String::as_str);
    let (ignored, rest): (Vec<&str>, Vec<&str>) =
        named.partition(|p| cow::ignored(&rules, p, false));
    if !ignored.is_empty() {
        return Err(LeftOut(format!(
            "the project's .shadowignore leaves out {}, changed in '{}'; nothing was done. \
             Change .shadowignore or undo those changes in the workspace",
            ignored.join(", "),
            ws.name
        ))
        .into());
    }
    let generated: Vec<&str> = rest
        .into_iter()
        .filter(|p| cow::in_generated(root, &rules, p, &mut seen))
        .collect();
    if !generated.is_empty() {
        return Err(LeftOut(format!(
            "the project now treats the folder of {} as build output, changed in '{}'; nothing \
             was done. Move those files to another folder or undo those changes in the workspace",
            generated.join(", "),
            ws.name
        ))
        .into());
    }
    Ok(paths)
}

/// What a workspace's version of a path is merged with: the project's file, or what an
/// earlier workspace of the same merge made of it.
struct Theirs<'a> {
    entry: Option<FileEntry>,
    prior: Option<&'a Decision>,
}

impl<'a> Theirs<'a> {
    fn new(root: &Path, path: &str, prior: Option<&'a Decision>) -> Result<Self> {
        let entry = match prior {
            None => merger::current(root, path)?,
            Some(Decision::Write(Content::File { entry, .. })) => Some(entry.clone()),
            Some(Decision::Write(Content::Bytes(blob))) => Some(FileEntry {
                size: blob.bytes.len() as u64,
                hash: sha256(&blob.bytes),
                kind: blob.kind,
                mtime: None,
            }),
            Some(_) => None,
        };
        Ok(Self { entry, prior })
    }

    fn read(&self, root: &Path, path: &str) -> Result<Option<Blob>> {
        match self.prior {
            None => read_listed(root, path, self.entry.as_ref()),
            Some(Decision::Write(content)) => content.read().map(Some),
            Some(_) => Ok(None),
        }
    }
}

/// A path the manifest does not list is absent, even if a link out of the project is there.
fn read_listed(dir: &Path, path: &str, entry: Option<&FileEntry>) -> Result<Option<Blob>> {
    match entry {
        Some(_) => Blob::read(dir, path),
        None => Ok(None),
    }
}

/// A workspace being merged: its files, and the ones it started from.
struct Side<'a> {
    ws: &'a Workspace,
    files: Manifest,
    base_dir: PathBuf,
    base: Manifest,
}

impl Side<'_> {
    fn decide(
        &self,
        root: &Path,
        path: &str,
        theirs: &Theirs,
        theirs_label: &str,
    ) -> Result<Decision> {
        let dir = Path::new(&self.ws.path);
        let (base, ours) = (self.base.get(path), self.files.get(path));
        let is_theirs = |entry| identity(theirs.entry.as_ref()) == identity(entry);

        // Only the workspace changed the path (or both made the same change), so its file
        // is the result.
        if theirs.prior.is_none()
            && (is_theirs(base) || is_theirs(ours))
            && ours.is_none_or(|e| e.kind != Kind::Symlink)
        {
            // The project still has the workspace's base, so its line endings win.
            let base_dir = (base.is_some() && is_theirs(base)).then_some(self.base_dir.as_path());
            return take_ours(path, ours, dir, base_dir, root);
        }
        let versions = Versions {
            base: read_listed(&self.base_dir, path, base)?,
            ours: read_listed(dir, path, ours)?,
            theirs: theirs.read(root, path)?,
        };
        let labels = Labels {
            ours: &self.ws.name,
            theirs: theirs_label,
        };
        Ok(versions.merge(labels, fingerprint(path, base, ours, theirs.entry.as_ref())))
    }
}

/// Decide every path that `ws` changed since its baseline.
///
/// `prior` holds the decisions of an earlier workspace, `prior_label`; they stand in
/// for the project's files. Paths that only the project changed need no decision.
fn merge_onto(
    engine: &Engine,
    ws: &Workspace,
    mut prior: BTreeMap<String, Decision>,
    prior_label: &str,
    used: &mut Used,
) -> Result<BTreeMap<String, Decision>> {
    let side = Side {
        ws,
        files: engine.workspace_manifest(ws)?,
        base_dir: engine.baseline_dir(ws),
        base: engine.baseline(ws)?,
    };
    let paths = changed_paths(engine, ws, &side.base, &side.files)?;
    // The manifest is a plain file: check its paths before using them.
    for path in &paths {
        merger::sanitize_rel(path)?;
    }

    let label = |prior: Option<&Decision>| prior.map_or("root", |_| prior_label);
    let merged = paths
        .into_par_iter()
        // An unresolved conflict has no content to merge onto yet.
        .filter(|path| !matches!(prior.get(path), Some(Decision::Conflict { .. })))
        .map(|path| {
            let theirs = Theirs::new(engine.root(), &path, prior.get(&path))?;
            let decision = side.decide(engine.root(), &path, &theirs, label(theirs.prior))?;
            Ok((path, decision, theirs.entry))
        })
        .collect::<Result<Vec<_>>>()?;

    for (path, decision, entry) in merged {
        let before = prior.get(&path);
        let decision = apply_saved_edit(engine, &path, decision, &ws.name, label(before), used)?;
        if before.is_none() {
            used.root.insert(path.clone(), entry);
        }
        prior.insert(path, decision);
    }
    Ok(prior)
}

/// Merge a workspace into the project.
pub fn promote(engine: &Engine, name: &str, dry_run: bool) -> Result<MergeReport> {
    promote_checked(engine, name, Mode::new(dry_run), &|| Ok(()))
}

/// [`promote`] with a check. `gate` is asked again after the wait for the merge turn,
/// which can be long.
pub fn promote_checked(
    engine: &Engine,
    name: &str,
    mode: Mode,
    gate: &dyn Fn() -> Result<()>,
) -> Result<MergeReport> {
    let mut ws = engine.find(name)?;
    crate::engine::workspace::check_not_copy(&ws)?;
    if !mode.applies() {
        return merge_held(engine, &ws, mode);
    }
    // Held across retries too. It blocks other merges, never edits by hand.
    let _turn = engine.merge_turn()?;
    gate().context("changed while waiting for another merge; run the merge again")?;
    let mut attempt = 1;
    loop {
        let result = merge_held(engine, &ws, mode);
        let stop = match result
            .as_ref()
            .map_err(|e| e.downcast_ref::<CheckStopped>())
        {
            Err(Some(stop)) if stop.changed => stop,
            _ => return result,
        };
        if attempt == CHECK_ATTEMPTS {
            return Err(CheckStopped::stop(format!(
                "{stop} {CHECK_ATTEMPTS} times; nothing was merged"
            )));
        }
        attempt += 1;
        eprintln!("{stop}; checking again ({attempt}/{CHECK_ATTEMPTS})");
        gate().map_err(|e| CheckStopped::stop(format!("{e:#}")))?;
        ws = engine.find(&ws.name)?;
    }
}

const CHECK_ATTEMPTS: u32 = 3;

/// Merge into the project, for a caller that already holds the merge turn.
fn merge_held(engine: &Engine, ws: &Workspace, mode: Mode) -> Result<MergeReport> {
    engine.check_idle(ws)?;
    if mode.applies() {
        sync_guard(ws)?;
        save_staged_edits(engine, &merge_key(&[ws]))?;
    }
    let mut used = Used::default();
    let plan = Plan {
        kind: MergeKind::Promotion,
        sources: &[ws],
        out: None,
        decisions: merge_onto(engine, ws, BTreeMap::new(), "root", &mut used)?,
        used,
    };
    plan.finish(engine, mode)
}

/// A merge that is worked out but not applied yet.
struct Plan<'a> {
    kind: MergeKind,
    sources: &'a [&'a Workspace],
    /// The new workspace to make; none merges into the project.
    out: Option<&'a str>,
    decisions: BTreeMap<String, Decision>,
    used: Used,
}

impl Plan<'_> {
    fn target(&self) -> &str {
        self.out.unwrap_or("root")
    }

    fn source_names(&self) -> Vec<String> {
        self.sources.iter().map(|w| w.name.clone()).collect()
    }

    /// Apply it as one step, or leave its conflicts in staging and the target as it was.
    fn finish(&self, engine: &Engine, mode: Mode) -> Result<MergeReport> {
        let key = merge_key(self.sources);
        let check = match mode {
            Mode::Preview => return self.preview(engine, &key),
            Mode::Apply(check) => check,
        };
        let staged = self.staged(engine.reset_staging(&key)?);
        let conflicts = self.stage_conflicts(&staged)?;
        if !conflicts.is_empty() {
            return Ok(MergeReport {
                conflicts_json: Some(record_conflicts(engine, self, &key, &conflicts)?),
                conflicts,
                ..self.stopped()
            });
        }
        for (path, decision) in &self.decisions {
            if let Decision::Write(content) = decision {
                content.write(&staged.dir, path)?;
            }
        }
        let check = check
            .map(|check| check.run(engine, self.sources, &staged))
            .transpose()?;
        if check.as_ref().is_some_and(|result| !result.passed) {
            let _ = fs::remove_dir_all(&staged.dir);
            return Ok(MergeReport {
                check,
                ..self.stopped()
            });
        }

        self.apply(engine, &staged)?;
        // The merge is in place: its resolutions and manifest are used up.
        for fingerprint in &self.used.resolutions {
            let _ = fs::remove_dir_all(engine.resolutions_dir().join(fingerprint));
        }
        let _ = fs::remove_file(engine.conflicts_json_path(&key));
        let _ = fs::remove_dir_all(&staged.dir);
        prune_resolutions(engine);
        for ws in self.sources {
            engine.end_review(ws)?;
        }
        Ok(MergeReport {
            check,
            ..self.merged(staged)
        })
    }

    fn preview(&self, engine: &Engine, key: &str) -> Result<MergeReport> {
        // Its own folder: an earlier conflict may still be being resolved in the usual one.
        let staged = self.staged(engine.reset_staging(&format!("{key}.preview"))?);
        let conflicts = self.stage_conflicts(&staged)?;
        let _ = fs::remove_dir_all(&staged.dir);
        let report = match conflicts.is_empty() {
            true => self.merged(staged),
            false => MergeReport {
                conflicts,
                ..self.stopped()
            },
        };
        Ok(MergeReport {
            dry_run: true,
            ..report
        })
    }

    fn merged(&self, staged: Staged) -> MergeReport {
        MergeReport {
            written: staged.writes,
            deleted: staged.deletes,
            output_workspace: self.out.map(str::to_string),
            ..MergeReport::new(self.kind)
        }
    }

    fn stopped(&self) -> MergeReport {
        MergeReport {
            clean: false,
            ..MergeReport::new(self.kind)
        }
    }

    /// The paths it writes and deletes; the files are still to be put into `dir`.
    fn staged(&self, dir: PathBuf) -> Staged {
        let mut staged = Staged {
            dir,
            ..Staged::default()
        };
        for (path, decision) in &self.decisions {
            match decision {
                Decision::Write(_) => staged.writes.push(path.clone()),
                Decision::Delete => staged.deletes.push(path.clone()),
                Decision::Conflict { .. } => {}
            }
        }
        staged
    }

    /// Its conflicts, with the files that have markers written to the staging folder.
    fn stage_conflicts(&self, staged: &Staged) -> Result<Vec<FileConflict>> {
        let clashes = file_and_folder(&staged.writes);
        let mut conflicts = Vec::new();
        for (path, decision) in &self.decisions {
            let (hunks, file, fingerprint) = match decision {
                Decision::Conflict {
                    hunks,
                    staged,
                    fingerprint,
                } => (hunks.clone(), staged.as_ref(), fingerprint.clone()),
                Decision::Write(_) if clashes.contains(path.as_str()) => {
                    let mut hunks = binary_hunks();
                    hunks[0].ours_snippet = "<a file and a folder have the same name>".into();
                    (hunks, None, fingerprint(path, None, None, None))
                }
                _ => continue,
            };
            if let Some(file) = file {
                file.write(&staged.dir, path)?;
            }
            conflicts.push(FileConflict {
                path: path.clone(),
                staged_path: staged.dir.join(snapshot::rel_path(path)),
                hunks,
                fingerprint,
                staged_hash: file.map(|blob| sha256(&blob.bytes)),
            });
        }
        Ok(conflicts)
    }

    /// Put the staged files in place and record the merge, with what undoes it.
    fn apply(&self, engine: &Engine, staged: &Staged) -> Result<()> {
        let op = Uuid::new_v4();
        let seen = &self.used.root;
        staged.check(engine.root())?;
        let undo = match self.out {
            None => engine.promote_staged(op, self.sources[0], staged, seen)?,
            Some(name) => {
                // Applied before the workspace is recorded, so a failure leaves no half-merged workspace.
                let out = engine.create_with(name, None, &Details::default(), |path| {
                    // An edit the merge did not see is in this copy, and would be overwritten here.
                    staged.check_unchanged(&path.join(BASELINE_DIR), seen)?;
                    staged.apply(path)
                })?;
                engine.keep_for_revert(
                    op,
                    &Staged {
                        dir: PathBuf::from(&out.path),
                        writes: staged.writes.clone(),
                        deletes: Vec::new(),
                    },
                )?;
                Undo::Create {
                    merged: Some(engine.workspace_manifest(&out)?),
                    name: out.name,
                }
            }
        };
        let details = format!(
            "merged {} into {}: {} written, {} deleted",
            self.source_names().join(", "),
            self.target(),
            staged.writes.len(),
            staged.deletes.len()
        );
        let operation = format!("{}-merge", self.kind.as_str());
        engine.record(op, &operation, details, Some(undo))
    }
}

/// The files among `writes` that another write needs as a folder.
fn file_and_folder(writes: &[String]) -> BTreeSet<&str> {
    let written: BTreeSet<&str> = writes.iter().map(String::as_str).collect();
    writes
        .iter()
        .flat_map(|path| Path::new(path).ancestors().skip(1))
        .filter_map(|dir| dir.to_str().filter(|dir| written.contains(dir)))
        .collect()
}

/// Write the conflicts manifest, for people and agents to resolve from, and log it.
fn record_conflicts(
    engine: &Engine,
    plan: &Plan,
    key: &str,
    conflicts: &[FileConflict],
) -> Result<PathBuf> {
    let names = plan.source_names();
    let json_path = engine.conflicts_json_path(key);
    write_conflicts_json(&json_path, plan.kind, &names, plan.target(), conflicts)?;
    prune_resolutions(engine);
    let details = format!("{} conflict(s) in {}", conflicts.len(), names.join(", "));
    let operation = format!("{}-conflict", plan.kind.as_str());
    // Not record(): nothing was merged, so older undo data stays.
    engine.db().put_operation(&OperationLog {
        id: Uuid::new_v4(),
        operation,
        timestamp: chrono::Utc::now(),
        details: Some(details),
        undo: None,
    })?;
    Ok(json_path)
}

/// A SHA-256 hex digest, as used to name resolution folders.
fn is_fingerprint(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Delete saved resolutions untouched for 30 days that no conflicts manifest mentions.
fn prune_resolutions(engine: &Engine) {
    let Ok(entries) = std::fs::read_dir(engine.resolutions_dir()) else {
        return;
    };
    let manifests: String = std::fs::read_dir(engine.root().join(".shadow/conflicts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect();
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 3600);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let newest = walkdir::WalkDir::new(entry.path())
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .filter_map(|e| e.metadata().ok()?.modified().ok())
            .max();
        if newest.is_some_and(|t| t < cutoff) && !manifests.contains(&name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Merge two workspaces into a new one, as if one were promoted after the other.
pub fn integrate(
    engine: &Engine,
    first: &str,
    second: &str,
    out: &str,
    dry_run: bool,
) -> Result<MergeReport> {
    // Taken first, so that the sources are read after the wait.
    let _turn = (!dry_run).then(|| engine.merge_turn()).transpose()?;
    let ws1 = engine.find(first)?;
    let ws2 = engine.find(second)?;
    crate::engine::workspace::check_not_copy(&ws1)?;
    crate::engine::workspace::check_not_copy(&ws2)?;
    engine.check_idle(&ws1)?;
    engine.check_idle(&ws2)?;

    if dry_run {
        engine.check_new_name(out)?;
    } else {
        sync_guard(&ws1)?;
        sync_guard(&ws2)?;
        save_staged_edits(engine, &merge_key(&[&ws1, &ws2]))?;
    }

    let mut used = Used::default();
    // Second goes first so that conflicts read `<<<<<<< first` / `>>>>>>> second`.
    let decisions = merge_onto(engine, &ws2, BTreeMap::new(), "root", &mut used)?;
    let decisions = merge_onto(engine, &ws1, decisions, second, &mut used)?;

    let plan = Plan {
        kind: MergeKind::Integration,
        sources: &[&ws1, &ws2],
        out: Some(out),
        decisions,
        used,
    };
    plan.finish(engine, Mode::new(dry_run))
}
