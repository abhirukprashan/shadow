// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Merge orchestration for both merge modes.
//!
//! * **Promotion** (`shadow merge <ws>`): squash the workspace HEAD state into
//!   the project root, staged in `.shadow/staging/<ws>/` and applied atomically.
//! * **Integration** (`shadow merge <a> <b> --out <new>`): combine the HEAD
//!   states of two finished workspaces into a brand-new CoW workspace without
//!   mutating the sources.
//!
//! Both paths run a line-level diff3 merge. Non-overlapping changes are merged
//! automatically; overlapping changes abort the merge, keep the target pristine
//! and are delivered either to a TTY or as a machine-readable
//! `.shadow/conflicts/<workspaces>.json` manifest.
//!
//! Edits made to the staged conflict files are picked up by the next merge
//! (see [`save_staged_edits`]), so resolving them there and retrying works.
//!
//! Decisions are evaluated in parallel (one task per changed path).

mod resolve;
mod revert;
mod sync;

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
use crate::merger::merger;
use crate::storage::models::{Details, OperationLog, Undo, Workspace};
use crate::utils::fs::hash_file;
use crate::utils::process::run_command;

/// What a merge relied on, to be used up or re-checked when it is applied.
#[derive(Default)]
struct Used {
    /// Fingerprints of the saved resolutions that went into the merge.
    resolutions: Vec<String>,
    /// What the project root held at each path when the merge read it.
    root: BTreeMap<String, Option<FileEntry>>,
}

/// Names the staging folder and manifest of a merge: merges of other workspaces do not touch them.
fn merge_key(sources: &[&Workspace]) -> String {
    let names: Vec<&str> = sources.iter().map(|w| w.name.as_str()).collect();
    names.join("+")
}

/// Which flavour of merge is being performed.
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

/// A conflict in a single file, with the staged path containing markers.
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
    /// Name of the newly created workspace (integration merges only).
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

/// A shell command that must pass on the merged result before the merge is applied.
pub struct Check<'a> {
    pub command: &'a str,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub command: String,
    /// 124 when the command was stopped at its timeout.
    pub exit_code: i32,
    /// The last 4000 characters of its output.
    pub output: String,
    pub passed: bool,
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

/// What to do with a single path.
enum Decision {
    Write(String, Content),
    Delete(String),
    /// Path, hunks, content to stage, fingerprint.
    Conflict(String, Vec<ConflictHunk>, Option<Blob>, String),
}

/// What a merge writes: bytes it built, or a file to copy without loading it.
enum Content {
    Bytes(Blob),
    File {
        source: PathBuf,
        entry: FileEntry,
        mode: u32,
    },
}

impl Content {
    /// The whole content, for when it must be merged line by line.
    fn read(&self) -> Result<Blob> {
        Ok(match self {
            Content::Bytes(blob) => blob.clone(),
            Content::File {
                source,
                entry,
                mode,
            } => Blob {
                kind: entry.kind,
                bytes: fs::read(source).with_context(|| format!("reading {}", source.display()))?,
                mode: *mode,
            },
        })
    }

    /// Write to `rel` below `dir`, copying a file on disk rather than through memory.
    fn write(&self, dir: &Path, rel: &str) -> Result<()> {
        let (source, entry, mode) = match self {
            Content::Bytes(blob) => return blob.write(dir, rel),
            Content::File {
                source,
                entry,
                mode,
            } => (source, entry, mode),
        };
        let path = dir.join(snapshot::rel_path(rel));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if path.symlink_metadata().is_ok() {
            fs::remove_file(&path)?;
        }
        // Not fs::copy: on Windows it keeps the old time, and build tools miss the change.
        if fs_utils::reflink(source, &path).is_err() {
            let mut input =
                fs::File::open(source).with_context(|| format!("reading {}", source.display()))?;
            std::io::copy(&mut input, &mut fs::File::create(&path)?)?;
        }
        #[cfg(unix)]
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(*mode))?;
        #[cfg(not(unix))]
        let _ = mode;
        let (hash, _) = hash_file(&path)?;
        anyhow::ensure!(
            hash == entry.hash,
            "'{rel}' changed while it was being merged; try again"
        );
        Ok(())
    }
}

/// What decides whether two sides hold the same file: its content hash and kind.
fn identity(entry: Option<&FileEntry>) -> Option<(&str, Kind)> {
    entry.map(|e| (e.hash.as_str(), e.kind))
}

/// The mode of a merged file: an existing project file keeps its own, and the executable bit follows `kind`.
fn merged_mode(kind: Kind, mode: u32) -> u32 {
    match kind {
        Kind::Executable => mode | ((mode & 0o444) >> 2),
        _ => mode & !0o111,
    }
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

/// `Some(true)` if every line ends in CRLF, `Some(false)` if none does, else `None` (mixed).
fn crlf(text: &str) -> Option<bool> {
    let (crlf, lf) = (text.matches("\r\n").count(), text.matches('\n').count());
    (crlf == 0 || crlf == lf).then_some(crlf > 0)
}

/// `ours` in the line endings of `theirs`, when only the workspace changed a text file's CRLF style.
fn restyle(ours: &[u8], base: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let (o, b, t) = (
        diff3::as_text(ours)?,
        diff3::as_text(base)?,
        diff3::as_text(theirs)?,
    );
    let (tb, ob) = (crlf(t)?, crlf(o)?);
    (crlf(b)? == tb && ob != tb).then(|| {
        let lf = o.replace("\r\n", "\n");
        if tb { lf.replace('\n', "\r\n") } else { lf }.into_bytes()
    })
}

/// [`restyle`] for files on disk, skipping files of 8 MB or more. `ours` must
/// still hash to `hash`: a file swapped for a link must not pull in another file.
fn restyle_files(ours: &Path, hash: &str, base: &Path, theirs: &Path) -> Option<Vec<u8>> {
    const MAX: u64 = 8 << 20;
    let small = |p: &Path| fs::metadata(p).is_ok_and(|md| md.len() < MAX);
    if !(small(ours) && small(base) && small(theirs)) {
        return None;
    }
    let ours = fs::read(ours).ok()?;
    if sha256(&ours) != hash {
        return None;
    }
    restyle(&ours, &fs::read(base).ok()?, &fs::read(theirs).ok()?)
}

fn as_lf(text: &str, unify: bool) -> Cow<'_, str> {
    match unify {
        true => Cow::Owned(text.replace("\r\n", "\n")),
        false => Cow::Borrowed(text),
    }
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
    let mode = [&theirs, &ours]
        .into_iter()
        .flatten()
        .find(|b| b.kind != Kind::Symlink)
        .map_or(0o644, |b| b.mode);
    let with_mode = |kind: Kind, bytes: Vec<u8>| Blob {
        kind,
        bytes,
        mode: merged_mode(kind, mode),
    };

    if let Some(choice) = pick(&base, &ours, &theirs) {
        return match choice {
            Some(b) => {
                // Only the workspace changed it: keep the project's line endings.
                let restyled = match (&base, &ours, &theirs) {
                    (Some(bs), Some(o), Some(t)) if bs.bytes == t.bytes => {
                        restyle(&o.bytes, &bs.bytes, &t.bytes)
                    }
                    _ => None,
                };
                let bytes = restyled.unwrap_or_else(|| b.bytes.clone());
                Decision::Write(path.to_string(), Content::Bytes(with_mode(b.kind, bytes)))
            }
            None => Decision::Delete(path.to_string()),
        };
    }

    // Both sides changed it, differently. The content and the executable bit of
    // plain files are merged separately; a file both added has an empty base.
    if let (Some(o), Some(t)) = (&ours, &theirs)
        && [&base, &ours, &theirs]
            .into_iter()
            .flatten()
            .all(|blob| blob.kind != Kind::Symlink)
    {
        let (base_kind, base_bytes) = match &base {
            Some(b) => (b.kind, &b.bytes[..]),
            None => (Kind::File, &[][..]),
        };
        let merged = match pick(base_bytes, &o.bytes[..], &t.bytes[..]) {
            Some(bytes) => Some((bytes.to_vec(), Vec::new())),
            None => merge_text([base_bytes, &o.bytes, &t.bytes], ours_label, theirs_label),
        };
        if let Some((bytes, conflicts)) = merged {
            let kind = pick(base_kind, o.kind, t.kind).unwrap_or(o.kind);
            let blob = with_mode(kind, bytes);
            return match conflicts.is_empty() {
                true => Decision::Write(path.to_string(), Content::Bytes(blob)),
                false => Decision::Conflict(path.to_string(), conflicts, Some(blob), id),
            };
        }
    }

    // Nothing to combine line by line: keep our version for inspection.
    Decision::Conflict(path.to_string(), binary_hunks(), ours, id)
}

/// Merge base, ours and theirs line by line; none if one of them is not text.
fn merge_text(
    files: [&[u8]; 3],
    ours_label: &str,
    theirs_label: &str,
) -> Option<(Vec<u8>, Vec<ConflictHunk>)> {
    let [base, ours, theirs] = files.map(diff3::as_text);
    let texts = [base?, ours?, theirs?];

    // Files that differ in CRLF/LF only are merged as LF, then get the project's style.
    let styles = texts.map(crlf);
    let unify = styles.iter().all(Option::is_some) && styles.iter().any(|s| *s != styles[2]);
    let texts = texts.map(|text| as_lf(text, unify));
    let [base, ours, theirs] = texts.each_ref().map(|text| diff3::split_lines(text));

    let (lines, conflicts) =
        match diff3::merge_lines(&base, &ours, &theirs, ours_label, theirs_label) {
            MergeOutcome::Clean(lines) => (lines, Vec::new()),
            MergeOutcome::Conflicted { lines, conflicts } => (lines, conflicts),
        };
    let mut text = lines.join("\n");
    if unify && styles[2] == Some(true) {
        text = text.replace('\n', "\r\n");
    }
    Some((text.into_bytes(), conflicts))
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

/// The project's rules leave out files that the workspace changed.
#[derive(Debug)]
pub struct LeftOut(String);

impl std::fmt::Display for LeftOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LeftOut {}

/// What `ws` changed, or an error naming the changed files that the project's rules leave out:
/// dropping them quietly would lose the work when the workspace is removed.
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
    mut prior: BTreeMap<String, Decision>,
    prior_label: &str,
    used: &mut Used,
) -> Result<BTreeMap<String, Decision>> {
    let base_dir = engine.baseline_dir(ws);
    let ours_dir = Path::new(&ws.path);
    let base = engine.baseline(ws)?;
    let ours = engine.workspace_manifest(ws)?;
    let paths = changed_paths(engine, ws, &base, &ours)?;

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
            let root = engine.root();
            let (be, oe) = (base.get(&path), ours.get(&path));
            let (te, theirs_label) = match prior.get(&path) {
                Some(Decision::Write(_, Content::Bytes(blob))) => {
                    let entry = FileEntry {
                        size: blob.bytes.len() as u64,
                        hash: sha256(&blob.bytes),
                        kind: blob.kind,
                        mtime: None,
                    };
                    (Some(entry), prior_label)
                }
                Some(Decision::Write(_, Content::File { entry, .. })) => {
                    (Some(entry.clone()), prior_label)
                }
                Some(_) => (None, prior_label),
                None => (merger::current(root, &path)?, "root"),
            };
            let from_root = (!prior.contains_key(&path)).then(|| te.clone());

            // Only the workspace changed the path (or both made the same change), so its file is the result.
            let theirs_unchanged =
                identity(te.as_ref()) == identity(be) || identity(te.as_ref()) == identity(oe);
            if !prior.contains_key(&path)
                && theirs_unchanged
                && oe.is_none_or(|e| e.kind != Kind::Symlink)
            {
                let decision = match oe {
                    None => Decision::Delete(path.clone()),
                    Some(oe) => {
                        let mode = snapshot::mode(root, &path)?
                            .or(snapshot::mode(ours_dir, &path)?)
                            .unwrap_or(0o644);
                        let mode = merged_mode(oe.kind, mode);
                        let restyled = match be {
                            Some(_) if identity(te.as_ref()) == identity(be) => restyle_files(
                                &ours_dir.join(snapshot::rel_path(&path)),
                                &oe.hash,
                                &base_dir.join(snapshot::rel_path(&path)),
                                &root.join(snapshot::rel_path(&path)),
                            ),
                            _ => None,
                        };
                        let content = match restyled {
                            Some(bytes) => Content::Bytes(Blob {
                                kind: oe.kind,
                                bytes,
                                mode,
                            }),
                            None => Content::File {
                                source: ours_dir.join(snapshot::rel_path(&path)),
                                entry: oe.clone(),
                                mode,
                            },
                        };
                        Decision::Write(path.clone(), content)
                    }
                };
                return Ok((path, decision, from_root, theirs_label));
            }

            // Paths the manifests do not list count as absent even if something
            // is there, such as a link out of the project.
            let read = |dir: &Path, entry: Option<&FileEntry>| match entry {
                Some(_) => Blob::read(dir, &path),
                None => Ok(None),
            };
            let b = read(&base_dir, be)?;
            let o = read(ours_dir, oe)?;
            let t = match prior.get(&path) {
                Some(Decision::Write(_, content)) => Some(content.read()?),
                Some(_) => None,
                None => read(root, te.as_ref())?,
            };
            let id = fingerprint(&path, be, oe, te.as_ref());
            let decision = merge_path(&path, b, o, t, &ws.name, theirs_label, id);
            Ok((path, decision, from_root, theirs_label))
        })
        .collect::<Result<Vec<_>>>()?;

    for (path, decision, from_root, theirs_label) in merged {
        if let Some(entry) = from_root {
            used.root.insert(path.clone(), entry);
        }
        let decision = apply_saved_edit(engine, decision, &ws.name, theirs_label, used)?;
        prior.insert(path, decision);
    }
    Ok(prior)
}

/// Promotion merge: squash a workspace's HEAD into the project root.
pub fn promote(engine: &Engine, name: &str, dry_run: bool) -> Result<MergeReport> {
    promote_checked(engine, name, dry_run, None, &|| Ok(()))
}

/// [`promote`] that first runs `check` on the merged result; a failing check applies nothing.
/// `gate` is asked again once the merge has its turn, since the wait can be long.
pub fn promote_checked(
    engine: &Engine,
    name: &str,
    dry_run: bool,
    check: Option<&Check>,
    gate: &dyn Fn() -> Result<()>,
) -> Result<MergeReport> {
    let ws = engine.find(name)?;
    merge_into_project(engine, &ws, dry_run, check, gate)
}

fn merge_into_project(
    engine: &Engine,
    ws: &Workspace,
    dry_run: bool,
    check: Option<&Check>,
    gate: &dyn Fn() -> Result<()>,
) -> Result<MergeReport> {
    crate::engine::workspace::check_not_copy(ws)?;
    // Held until the merge is applied, also across retries: it blocks other merges, never the person's edits.
    let _turn = (!dry_run).then(|| engine.merge_turn()).transpose()?;
    if !dry_run {
        gate().context("changed while waiting for another merge; run the merge again")?;
    }
    let mut ws = ws.clone();
    let mut attempt = 1;
    loop {
        let result = merge_held(engine, &ws, dry_run, check);
        let Some(stop) = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<CheckStopped>())
            .filter(|stop| stop.changed)
        else {
            return result;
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

/// A check that stopped a merge before anything was applied.
#[derive(Debug)]
pub struct CheckStopped {
    message: String,
    /// Something moved while it ran, so checking again may pass.
    changed: bool,
}

impl CheckStopped {
    pub fn stop(message: String) -> anyhow::Error {
        let changed = false;
        Self { message, changed }.into()
    }

    fn changed(message: String) -> anyhow::Error {
        let changed = true;
        Self { message, changed }.into()
    }
}

impl std::fmt::Display for CheckStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CheckStopped {}

/// `merge_into_project` for a caller that already holds the merge turn.
fn merge_held(
    engine: &Engine,
    ws: &Workspace,
    dry_run: bool,
    check: Option<&Check>,
) -> Result<MergeReport> {
    engine.check_idle(ws)?;
    if !dry_run {
        sync_guard(ws)?;
        save_staged_edits(engine, &merge_key(&[ws]))?;
    }

    let mut used = Used::default();
    let decisions = merge_onto(engine, ws, BTreeMap::new(), "root", &mut used)?;

    let plan = Plan {
        kind: MergeKind::Promotion,
        sources: &[ws],
        out: None,
        decisions,
        used,
    };
    let report = finalize(engine, &plan, dry_run, check)?;
    if report.clean && !dry_run {
        engine.end_review(ws)?;
    }
    Ok(report)
}

/// Keep, for a `merge --out`, the files it wrote (`merged/`) and what the project had at those paths (`root/`).
fn keep_merge_files(engine: &Engine, op: Uuid, merged: &Path, writes: &[String]) -> Result<()> {
    let dir = engine.undo_dir(op);
    for rel in writes {
        let rp = snapshot::rel_path(rel);
        if merged.join(&rp).symlink_metadata().is_ok() {
            cow::clone_entry(&merged.join(&rp), &dir.join("merged").join(&rp))?;
        }
        if merger::occupied(engine.root(), rel) {
            cow::clone_entry(&engine.root().join(&rp), &dir.join("root").join(&rp))?;
        }
    }
    Ok(())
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

    /// The paths it writes and the paths it deletes.
    fn paths(&self) -> (Vec<String>, Vec<String>) {
        let (mut writes, mut deletes) = (Vec::new(), Vec::new());
        for decision in self.decisions.values() {
            match decision {
                Decision::Write(path, _) => writes.push(path.clone()),
                Decision::Delete(path) => deletes.push(path.clone()),
                Decision::Conflict(..) => {}
            }
        }
        (writes, deletes)
    }
}

/// Apply `plan` as one step, or leave its conflicts in staging and the target as it was.
fn finalize(
    engine: &Engine,
    plan: &Plan,
    dry_run: bool,
    check: Option<&Check>,
) -> Result<MergeReport> {
    let key = merge_key(plan.sources);
    // A preview must not wipe the files of an earlier conflict being resolved.
    let staging = engine.reset_staging(&match dry_run {
        true => format!("{key}.preview"),
        false => key.clone(),
    })?;
    let (writes, deletes) = plan.paths();
    let report = MergeReport {
        dry_run,
        ..MergeReport::new(plan.kind)
    };

    let conflicts = stage_conflicts(plan, &writes, &staging)?;
    if !conflicts.is_empty() {
        let conflicts_json = match dry_run {
            true => {
                let _ = fs::remove_dir_all(&staging);
                None
            }
            false => Some(record_conflicts(engine, plan, &key, &conflicts)?),
        };
        return Ok(MergeReport {
            clean: false,
            conflicts,
            conflicts_json,
            ..report
        });
    }
    if dry_run {
        let _ = fs::remove_dir_all(&staging);
        return Ok(MergeReport {
            written: writes,
            deleted: deletes,
            output_workspace: plan.out.map(str::to_string),
            ..report
        });
    }

    for decision in plan.decisions.values() {
        if let Decision::Write(path, content) = decision {
            content.write(&staging, path)?;
        }
    }
    let check = check
        .map(|check| check_staged(engine, check, plan.sources, &staging, &writes, &deletes))
        .transpose()?;
    if check.as_ref().is_some_and(|result| !result.passed) {
        let _ = fs::remove_dir_all(&staging);
        return Ok(MergeReport {
            clean: false,
            check,
            ..report
        });
    }

    apply_staged(engine, plan, &staging, &writes, &deletes)?;

    // The merge is in place, so its resolutions are spent, and the manifest
    // describes staged files that no longer exist.
    for fingerprint in &plan.used.resolutions {
        let _ = fs::remove_dir_all(engine.resolutions_dir().join(fingerprint));
    }
    let _ = fs::remove_file(engine.conflicts_json_path(&key));
    let _ = fs::remove_dir_all(&staging);
    prune_resolutions(engine);

    Ok(MergeReport {
        written: writes,
        deleted: deletes,
        output_workspace: plan.out.map(str::to_string),
        check,
        ..report
    })
}

/// The conflicts of `plan`, with the files that have markers written to `staging`.
fn stage_conflicts(plan: &Plan, writes: &[String], staging: &Path) -> Result<Vec<FileConflict>> {
    // A file written where another write needs a folder of the same name.
    let written: BTreeSet<&str> = writes.iter().map(String::as_str).collect();
    let clashes: BTreeSet<&str> = writes
        .iter()
        .flat_map(|path| Path::new(path).ancestors().skip(1))
        .filter_map(|dir| dir.to_str().filter(|dir| written.contains(dir)))
        .collect();

    let mut conflicts = Vec::new();
    for decision in plan.decisions.values() {
        match decision {
            Decision::Write(path, _) if clashes.contains(path.as_str()) => {
                let mut hunks = binary_hunks();
                hunks[0].ours_snippet = "<a file and a folder have the same name>".into();
                conflicts.push(FileConflict {
                    path: path.clone(),
                    staged_path: staging.join(snapshot::rel_path(path)),
                    hunks,
                    fingerprint: fingerprint(path, None, None, None),
                    staged_hash: None,
                });
            }
            Decision::Conflict(path, hunks, staged, fingerprint) => {
                if let Some(blob) = staged {
                    blob.write(staging, path)?;
                }
                conflicts.push(FileConflict {
                    path: path.clone(),
                    staged_path: staging.join(snapshot::rel_path(path)),
                    hunks: hunks.clone(),
                    fingerprint: fingerprint.clone(),
                    staged_hash: staged.as_ref().map(|blob| sha256(&blob.bytes)),
                });
            }
            _ => {}
        }
    }
    Ok(conflicts)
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

/// Run the check on the staged merge; an error if what it merges changed meanwhile.
fn check_staged(
    engine: &Engine,
    check: &Check,
    sources: &[&Workspace],
    staging: &Path,
    writes: &[String],
    deletes: &[String],
) -> Result<CheckResult> {
    let files = |ws: &&Workspace| snapshot::compute(Path::new(&ws.path));
    // By id: a revert copy is internal, so `find` would not see it.
    let states = || -> Result<Vec<_>> {
        let all = engine.db().workspaces()?;
        let state = |ws: &&Workspace| all.iter().find(|w| w.id == ws.id).map(|w| w.state);
        Ok(sources.iter().map(state).collect())
    };
    let root_before = snapshot::compute(engine.root())?;
    let files_before: Vec<Manifest> = sources.iter().map(files).collect::<Result<_>>()?;
    let states_before = states()?;

    let result = run_check(engine, check, &sources[0].name, staging, writes, deletes)
        .map_err(|e| CheckStopped::stop(format!("{e:#}")))?;
    if !result.passed {
        return Ok(result);
    }

    // The database was let go during the check: other agents may have acted.
    let mut changed = None;
    for (ws, before) in sources.iter().zip(&files_before) {
        if files(ws)? != *before {
            changed = Some(format!("'{}' changed during the check", ws.name));
            break;
        }
    }
    if changed.is_none()
        && (snapshot::compute(engine.root())? != root_before || states()? != states_before)
    {
        changed = Some("project changed during the check".to_string());
    }
    match changed {
        Some(message) => {
            let _ = fs::remove_dir_all(staging);
            Err(CheckStopped::changed(message))
        }
        None => Ok(result),
    }
}

/// Put the staged files in place and record the merge, with what undoes it.
fn apply_staged(
    engine: &Engine,
    plan: &Plan,
    staging: &Path,
    writes: &[String],
    deletes: &[String],
) -> Result<()> {
    let op = Uuid::new_v4();
    let seen = &plan.used.root;
    merger::check(engine.root(), writes, deletes)?;
    let undo = match plan.out {
        None => engine.promote_staged(op, plan.sources[0], writes, deletes, staging, seen)?,
        Some(name) => {
            // Applied before the workspace is recorded, so a failure leaves no half-merged workspace.
            let out = engine.create_with(name, None, &Details::default(), |path| {
                // An edit the merge did not see is in this copy, and would be overwritten here.
                let baseline = path.join(BASELINE_DIR);
                merger::check_unchanged(&baseline, writes.iter().chain(deletes), seen)?;
                merger::apply(staging, path, writes, deletes)
            })?;
            keep_merge_files(engine, op, Path::new(&out.path), writes)?;
            let merged = engine.workspace_manifest(&out)?;
            Undo::Create {
                name: out.name,
                merged: Some(merged),
            }
        }
    };
    let details = format!(
        "merged {} into {}: {} written, {} deleted",
        plan.source_names().join(", "),
        plan.target(),
        writes.len(),
        deletes.len()
    );
    let operation = format!("{}-merge", plan.kind.as_str());
    engine.record(op, &operation, details, Some(undo))
}

/// A SHA-256 hex digest, as used to name resolution folders.
fn is_fingerprint(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Run `check` in a temporary copy of the project with the staged merge applied, then remove the copy.
fn run_check(
    engine: &Engine,
    check: &Check,
    label: &str,
    staging: &Path,
    writes: &[String],
    deletes: &[String],
) -> Result<CheckResult> {
    let name = format!(
        "check-{}-{}",
        &label[..label.len().min(40)],
        &Uuid::new_v4().simple().to_string()[..8]
    );
    // Copies, not moves: the staged files are still needed when the merge is applied.
    let details = Details {
        internal: true,
        ..Details::default()
    };
    let copy = engine.create_unrecorded(&name, None, &details, |path| {
        for rel in writes {
            // A staged link is copied as a link, not followed.
            let target = path.join(snapshot::rel_path(rel));
            crate::co_w::cow::clone_entry(&staging.join(snapshot::rel_path(rel)), &target)
                .with_context(|| format!("copying '{rel}' for the check"))?;
        }
        for rel in deletes {
            let _ = fs::remove_file(path.join(snapshot::rel_path(rel)));
        }
        Ok(())
    })?;
    let ran = (|| -> Result<CheckResult> {
        let _alive = Heartbeat::new(Path::new(&copy.path)).start_refresher();
        // Other agents keep working while the check runs.
        engine.db().release()?;
        let mut command = match cfg!(windows) {
            true => std::process::Command::new("cmd"),
            false => std::process::Command::new("sh"),
        };
        command.args([if cfg!(windows) { "/C" } else { "-c" }, check.command]);
        command.current_dir(&copy.path);
        let (status, out, err) = run_command(
            &mut command,
            Some(check.timeout),
            check.command,
            Some(4000),
            None,
        )
        .with_context(|| format!("failed to run check `{}`", check.command))?;
        let exit_code = status.map_or(124, |s| s.code().unwrap_or(1));
        let text = format!("{}{}", out.text, err.text);
        let output: String = text
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Ok(CheckResult {
            command: check.command.to_string(),
            exit_code,
            output,
            passed: exit_code == 0,
        })
    })();
    // Removed whatever the check did: its copy is not work to undo.
    let removed = engine.discard(&copy);
    let result = ran?;
    removed?;
    Ok(result)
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

/// Integration merge: combine two workspaces into a new one.
///
/// The new workspace starts from the current root, so each source contributes
/// what it changed since its *own* baseline, exactly as promoting them one
/// after the other would. The sources may have been created at different times
/// and the root may have moved on since.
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
    let report = finalize(engine, &plan, dry_run, None)?;
    if report.clean && !dry_run {
        engine.end_review(&ws1)?;
        engine.end_review(&ws2)?;
    }
    Ok(report)
}
