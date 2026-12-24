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

use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::co_w::{cow, fs_utils};
use crate::engine::heartbeat::Heartbeat;
use crate::engine::snapshot::{self, Blob, FileEntry, Kind, Manifest, sha256};
use crate::engine::workspace::{BASELINE_DIR, BASELINE_FILE, Engine, check_unfrozen};
use crate::merger::diff3::{self, ConflictHunk, MergeOutcome};
use crate::merger::merger;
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
    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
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

    // Both sides changed it, differently. Plain files can still be combined:
    // the executable bit and the content are merged separately.
    // Both sides added the file: merge against an empty base.
    let empty = Blob {
        kind: Kind::File,
        bytes: Vec::new(),
        mode: 0o644,
    };
    if let (Some(o), Some(t)) = (&ours, &theirs)
        && [base.as_ref(), Some(o), Some(t)]
            .into_iter()
            .flatten()
            .all(|blob| blob.kind != Kind::Symlink)
    {
        let b = base.as_ref().unwrap_or(&empty);
        let kind = pick(b.kind, o.kind, t.kind).unwrap_or(o.kind);
        if let Some(bytes) = pick(&b.bytes, &o.bytes, &t.bytes) {
            return Decision::Write(
                path.to_string(),
                Content::Bytes(with_mode(kind, bytes.clone())),
            );
        }
        if let (Some(bs), Some(os), Some(ts)) = (
            diff3::as_text(&b.bytes),
            diff3::as_text(&o.bytes),
            diff3::as_text(&t.bytes),
        ) {
            // Files that differ in CRLF/LF only are merged as LF, then get the project's style.
            let styles = [crlf(bs), crlf(os), crlf(ts)];
            let unify =
                styles.iter().all(Option::is_some) && styles.iter().any(|s| *s != styles[2]);
            let lf = |s| as_lf(s, unify);
            let (bs, os, ts) = (lf(bs), lf(os), lf(ts));
            let (bl, ol, tl) = (
                diff3::split_lines(&bs),
                diff3::split_lines(&os),
                diff3::split_lines(&ts),
            );
            let finish = |lines: &[Cow<str>]| {
                let text = diff3::join_lines(lines);
                let text = match unify && styles[2] == Some(true) {
                    true => text.replace('\n', "\r\n"),
                    false => text,
                };
                with_mode(kind, text.into_bytes())
            };
            return match diff3::merge_lines(&bl, &ol, &tl, ours_label, theirs_label) {
                MergeOutcome::Clean(lines) => {
                    Decision::Write(path.to_string(), Content::Bytes(finish(&lines)))
                }
                MergeOutcome::Conflicted { lines, conflicts } => {
                    Decision::Conflict(path.to_string(), conflicts, Some(finish(&lines)), id)
                }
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
                None => {
                    let entry = match merger::occupied(root, &path) {
                        true => snapshot::entry(&root.join(snapshot::rel_path(&path)), &path)?,
                        false => None,
                    };
                    (entry, "root")
                }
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

/// Keep the edits a user or agent made to the staged conflict files.
///
/// Staging is wiped by every merge, so this must run first. Each edited file is
/// stored under its conflict's fingerprint. A missing file is not an edit:
/// clearing out staging must never delete anything from the project.
fn save_staged_edits(engine: &Engine, key: &str) -> Result<()> {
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
fn apply_saved_edit(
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

    let report = finalize(
        engine,
        MergeKind::Promotion,
        &decisions,
        &[ws],
        "root",
        None,
        &used,
        dry_run,
        check,
    )?;
    if report.clean && !dry_run {
        engine.end_review(ws)?;
    }
    Ok(report)
}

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
        kind: MergeKind::Promotion,
        clean: true,
        written: paths.to_vec(),
        deleted: Vec::new(),
        conflicts: Vec::new(),
        output_workspace: None,
        conflicts_json: None,
        dry_run: false,
        check: None,
        conflict_workspace: None,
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

/// Make the revert copy at `path` a three-way input: its files are those from before the merge
/// (`backup`), and its baseline the files the merge wrote (`merged`).
fn three_way_inputs(path: &Path, backup: &Path, merged: &Path, touched: &[String]) -> Result<()> {
    let base_file = path.join(BASELINE_FILE);
    let mut base: snapshot::Manifest = serde_json::from_slice(&fs::read(&base_file)?)?;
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
    Ok(fs_utils::write_atomic(
        &base_file,
        &serde_json::to_vec(&base)?,
    )?)
}

/// Shared finalisation: either abort with markers + JSON, or apply atomically.
#[allow(clippy::too_many_arguments)] // a dry run is one more flag; a struct would only rename them
fn finalize(
    engine: &Engine,
    kind: MergeKind,
    decisions: &BTreeMap<String, Decision>,
    sources: &[&Workspace],
    target_label: &str,
    output_workspace: Option<&str>,
    used: &Used,
    dry_run: bool,
    check: Option<&Check>,
) -> Result<MergeReport> {
    let key = merge_key(sources);
    // A preview must not wipe the files of an earlier conflict being resolved.
    let staging = engine.reset_staging(&match dry_run {
        true => format!("{key}.preview"),
        false => key.clone(),
    })?;
    let op = uuid::Uuid::new_v4();
    let names: Vec<String> = sources.iter().map(|w| w.name.clone()).collect();

    // A file written where another write needs a folder of the same name.
    let writes: Vec<&str> = decisions
        .iter()
        .filter(|(_, d)| matches!(d, Decision::Write(..)))
        .map(|(p, _)| p.as_str())
        .collect();
    let written: std::collections::BTreeSet<&str> = writes.iter().copied().collect();
    let clashes: std::collections::BTreeSet<&str> = writes
        .iter()
        .flat_map(|q| Path::new(q).ancestors().skip(1))
        .filter_map(|a| a.to_str().filter(|a| written.contains(a)))
        .collect();

    let mut conflicts: Vec<FileConflict> = Vec::new();
    for d in decisions.values() {
        if let Decision::Write(path, _) = d
            && clashes.contains(path.as_str())
        {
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
        if let Decision::Conflict(path, hunks, staged, fingerprint) = d {
            let staged_path = staging.join(snapshot::rel_path(path));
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
        let json_path = engine.conflicts_json_path(&key);
        if dry_run {
            let _ = std::fs::remove_dir_all(&staging);
        } else {
            write_conflicts_json(&json_path, kind, &names, target_label, &conflicts)?;
            prune_resolutions(engine);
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
        }
        return Ok(MergeReport {
            kind,
            clean: false,
            written: Vec::new(),
            deleted: Vec::new(),
            conflicts,
            output_workspace: None,
            conflicts_json: (!dry_run).then_some(json_path),
            dry_run,
            check: None,
            conflict_workspace: None,
        });
    }

    if dry_run {
        let _ = std::fs::remove_dir_all(&staging);
        return Ok(MergeReport {
            kind,
            clean: true,
            written: writes.iter().map(|p| p.to_string()).collect(),
            deleted: decisions
                .values()
                .filter_map(|d| match d {
                    Decision::Delete(p) => Some(p.clone()),
                    _ => None,
                })
                .collect(),
            conflicts: Vec::new(),
            output_workspace: output_workspace.map(|s| s.to_string()),
            conflicts_json: None,
            dry_run,
            check: None,
            conflict_workspace: None,
        });
    }

    // Clean merge: stage writes then apply.
    let mut write_paths = Vec::new();
    let mut delete_paths = Vec::new();
    for d in decisions.values() {
        match d {
            Decision::Write(path, content) => {
                content.write(&staging, path)?;
                write_paths.push(path.clone());
            }
            Decision::Delete(path) => delete_paths.push(path.clone()),
            Decision::Conflict(..) => unreachable!("conflicts handled above"),
        }
    }

    let mut passed = None;
    if let Some(check) = check {
        let seen = snapshot::compute(engine.root())?;
        let seen_ws: Vec<_> = sources
            .iter()
            .map(|s| snapshot::compute(Path::new(&s.path)))
            .collect::<Result<_>>()?;
        // By id: a revert copy is internal, so `find` would not see it.
        let states = || {
            sources
                .iter()
                .map(|s| {
                    let all = engine.db().workspaces()?;
                    Ok(all.into_iter().find(|w| w.id == s.id).map(|w| w.state))
                })
                .collect::<Result<Vec<_>>>()
        };
        let before = states()?;
        let result = run_check(
            engine,
            check,
            &sources[0].name,
            &staging,
            &write_paths,
            &delete_paths,
        )
        .map_err(|e| CheckStopped::stop(format!("{e:#}")))?;
        if !result.passed {
            let _ = std::fs::remove_dir_all(&staging);
            return Ok(MergeReport {
                kind,
                clean: false,
                written: Vec::new(),
                deleted: Vec::new(),
                conflicts: Vec::new(),
                output_workspace: None,
                conflicts_json: None,
                dry_run,
                check: Some(result),
                conflict_workspace: None,
            });
        }
        for (s, was) in sources.iter().zip(&seen_ws) {
            if snapshot::compute(Path::new(&s.path))? != *was {
                let _ = std::fs::remove_dir_all(&staging);
                let message = format!("'{}' changed during the check", s.name);
                return Err(CheckStopped::changed(message));
            }
        }
        // The database was let go during the check: other agents may have acted.
        if snapshot::compute(engine.root())? != seen || states()? != before {
            let _ = std::fs::remove_dir_all(&staging);
            let message = "project changed during the check".to_string();
            return Err(CheckStopped::changed(message));
        }
        passed = Some(result);
    }

    merger::check(engine.root(), &write_paths, &delete_paths)?;
    let undo = match kind {
        MergeKind::Promotion => engine.promote_staged(
            op,
            sources[0],
            &write_paths,
            &delete_paths,
            &staging,
            &used.root,
        )?,
        MergeKind::Integration => {
            let out_name = output_workspace
                .ok_or_else(|| anyhow::anyhow!("integration merge requires --out"))?;
            // Applied before the workspace is recorded, so a failure leaves no half-merged workspace.
            let out = engine.create_with(out_name, None, &Details::default(), |path| {
                // An edit the merge did not see is in this copy, and would be overwritten here.
                let copied = path.join(BASELINE_DIR);
                for rel in write_paths.iter().chain(&delete_paths) {
                    let now = match merger::occupied(&copied, rel) {
                        true => snapshot::entry(&copied.join(snapshot::rel_path(rel)), rel)?,
                        false => None,
                    };
                    if used.root.get(rel).is_some_and(|seen| *seen != now) {
                        anyhow::bail!(
                            "'{rel}' changed in the project during the merge; nothing was merged, \
                             try again"
                        );
                    }
                }
                merger::apply(&staging, path, &write_paths, &delete_paths)
            })?;
            keep_merge_files(engine, op, Path::new(&out.path), &write_paths)?;
            let merged = engine.workspace_manifest(&out)?;
            Undo::Create {
                name: out.name,
                merged: Some(merged),
            }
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
    for fingerprint in &used.resolutions {
        let _ = std::fs::remove_dir_all(engine.resolutions_dir().join(fingerprint));
    }
    let _ = std::fs::remove_file(engine.conflicts_json_path(&key));
    let _ = std::fs::remove_dir_all(&staging);
    prune_resolutions(engine);

    Ok(MergeReport {
        kind,
        clean: true,
        written: write_paths,
        deleted: delete_paths,
        conflicts: Vec::new(),
        output_workspace: output_workspace.map(|s| s.to_string()),
        conflicts_json: None,
        dry_run,
        check: passed,
        conflict_workspace: None,
    })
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
        let (status, out, err) = crate::cli::commands::run_command(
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

/// Serialisable manifest written to `.shadow/conflicts/<workspaces>.json`.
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
    crate::co_w::fs_utils::write_atomic(path, &serde_json::to_vec_pretty(&manifest)?)
        .with_context(|| format!("writing conflicts manifest to {}", path.display()))?;
    Ok(())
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

    let report = finalize(
        engine,
        MergeKind::Integration,
        &decisions,
        &[&ws1, &ws2],
        out,
        Some(out),
        &used,
        dry_run,
        None,
    )?;
    if report.clean && !dry_run {
        engine.end_review(&ws1)?;
        engine.end_review(&ws2)?;
    }
    Ok(report)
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
fn has_marker_line(bytes: &[u8]) -> bool {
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
fn check_edited(file: &Path, path: &str) -> Result<()> {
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

/// Name of the file in a workspace listing the paths its last sync left in conflict.
pub const SYNC_CONFLICTS: &str = ".shadow-sync-conflicts.json";

/// Folder in a workspace holding its own version of each sync conflict.
pub const SYNC_SIDES: &str = ".shadow-sync-sides";

/// The paths `ws` listed as sync conflicts, whether or not they still have markers.
fn sync_listing(ws: &Workspace) -> Result<Vec<String>> {
    match fs::read(Path::new(&ws.path).join(SYNC_CONFLICTS)) {
        Ok(raw) => Ok(serde_json::from_slice(&raw)?),
        Err(_) => Ok(Vec::new()),
    }
}

/// Settle sync conflict `path` of `ws` by writing one side's whole file, then forget it.
fn take_sync_side(engine: &Engine, ws: &Workspace, path: &str, side: &str) -> Result<()> {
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
fn sync_guard(ws: &Workspace) -> Result<()> {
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

fn remove_entry(dir: &Path, rel: &str) -> Result<()> {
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

        crate::co_w::fs_utils::write_atomic(
            &ws_dir.join(crate::engine::workspace::BASELINE_FILE),
            &serde_json::to_vec(&baseline)?,
        )?;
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
