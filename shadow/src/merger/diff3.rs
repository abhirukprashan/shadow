// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Line-level three-way (diff3) merging with Git-compatible conflict markers.
//!
//! Given a shared `base` and two derived versions (`ours`, `theirs`) the merge
//! is performed hunk-by-hunk:
//!
//! * changes to non-overlapping line ranges are merged automatically;
//! * changes to overlapping ranges are reported as [`ConflictHunk`]s and, when
//!   materialised, written using standard `<<<<<<<` / `=======` / `>>>>>>>`
//!   markers so that native IDE merge UIs light up.
//!
//! Lines are borrowed from the inputs. Only marker lines are allocated.

use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffOp, DiffTag, capture_diff_slices_deadline};
use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, Instant};

/// A conflicting region, expressed as 1-based inclusive line ranges in each of
/// the three inputs, together with the competing snippets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictHunk {
    pub base_start: usize,
    pub base_end: usize,
    pub ours_start: usize,
    pub ours_end: usize,
    pub theirs_start: usize,
    pub theirs_end: usize,
    pub base_snippet: String,
    pub ours_snippet: String,
    pub theirs_snippet: String,
}

/// The result of merging one file's lines.
#[derive(Debug, Clone)]
pub enum MergeOutcome<'a> {
    /// No overlapping changes; the merged lines are conflict-free.
    Clean(Vec<Cow<'a, str>>),
    /// Overlapping changes were found. `lines` contains the merged content with
    /// Git conflict markers already injected.
    Conflicted {
        lines: Vec<Cow<'a, str>>,
        conflicts: Vec<ConflictHunk>,
    },
}

/// A run of changed lines: where it is in the base, and in the changed side.
#[derive(Debug, Clone)]
struct Hunk {
    base: Range<usize>,
    side: Range<usize>,
}

/// The differences between two texts, equal parts included.
pub fn compare(old: &[&str], new: &[&str]) -> Vec<DiffOp> {
    // shortcut: files with nothing in common get a coarser diff after 5 s.
    let deadline = Some(Instant::now() + Duration::from_secs(5));
    capture_diff_slices_deadline(Algorithm::Myers, old, new, deadline)
}

/// The gaps between the parts that `base` and `side` share.
fn diff_hunks(base: &[&str], side: &[&str]) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    let (mut b, mut s) = (0, 0);
    let ops = compare(base, side);
    let shared = ops.iter().filter(|op| op.tag() == DiffTag::Equal);
    let end = (base.len()..base.len(), side.len()..side.len());
    for (old, new) in shared
        .map(|op| (op.old_range(), op.new_range()))
        .chain([end])
    {
        if b < old.start || s < new.start {
            hunks.push(Hunk {
                base: b..old.start,
                side: s..new.start,
            });
        }
        (b, s) = (old.end, new.end);
    }
    hunks
}

/// Changes of both sides that touch, so they must be merged together.
struct Cluster<'h> {
    base: Range<usize>,
    ours: &'h [Hunk],
    theirs: &'h [Hunk],
}

/// Take the next cluster off the front of both lists.
fn next_cluster<'h>(ours: &mut &'h [Hunk], theirs: &mut &'h [Hunk]) -> Option<Cluster<'h>> {
    let first = ours.first().into_iter().chain(theirs.first());
    let mut base = first.min_by_key(|h| h.base.start)?.base.clone();

    let (mut i, mut j) = (0, 0);
    while grow(&mut base, ours, &mut i) || grow(&mut base, theirs, &mut j) {}

    Some(Cluster {
        base,
        ours: ours.split_off(..i)?,
        theirs: theirs.split_off(..j)?,
    })
}

/// Widen `base` over the next hunk, if they overlap or insert at the same point.
fn grow(base: &mut Range<usize>, hunks: &[Hunk], next: &mut usize) -> bool {
    match hunks.get(*next) {
        Some(h) if h.base.start < base.end || h.base == *base => {
            base.end = base.end.max(h.base.end);
            *next += 1;
            true
        }
        _ => false,
    }
}

/// The lines of a side that stand for `base`, given its hunks there.
fn span(hunks: &[Hunk], base: &Range<usize>) -> Range<usize> {
    let (first, last) = (&hunks[0], &hunks[hunks.len() - 1]);
    let before = first.base.start - base.start;
    let after = base.end - last.base.end;
    first.side.start - before..last.side.end + after
}

fn borrowed<'a>(lines: &[&'a str]) -> impl Iterator<Item = Cow<'a, str>> {
    lines.iter().map(|l| Cow::Borrowed(*l))
}

pub fn merge_lines<'a>(
    base: &[&'a str],
    ours: &[&'a str],
    theirs: &[&'a str],
    ours_label: &str,
    theirs_label: &str,
) -> MergeOutcome<'a> {
    let (our_hunks, their_hunks) = (diff_hunks(base, ours), diff_hunks(base, theirs));
    let (mut our_left, mut their_left) = (&our_hunks[..], &their_hunks[..]);
    let (mut lines, mut conflicts) = (Vec::new(), Vec::new());
    let mut pos = 0;

    while let Some(c) = next_cluster(&mut our_left, &mut their_left) {
        lines.extend(borrowed(&base[pos..c.base.start]));
        pos = c.base.end;

        if c.theirs.is_empty() {
            lines.extend(borrowed(&ours[span(c.ours, &c.base)]));
            continue;
        }
        if c.ours.is_empty() {
            lines.extend(borrowed(&theirs[span(c.theirs, &c.base)]));
            continue;
        }

        let (o, t) = (span(c.ours, &c.base), span(c.theirs, &c.base));
        let (our_lines, their_lines) = (&ours[o.clone()], &theirs[t.clone()]);
        if our_lines == their_lines {
            lines.extend(borrowed(our_lines));
            continue;
        }
        lines.push(format!("<<<<<<< {ours_label}").into());
        lines.extend(borrowed(our_lines));
        lines.push("=======".into());
        lines.extend(borrowed(their_lines));
        lines.push(format!(">>>>>>> {theirs_label}").into());
        // 1-based and inclusive: an empty side ends one line before it starts.
        conflicts.push(ConflictHunk {
            base_start: c.base.start + 1,
            base_end: c.base.end,
            ours_start: o.start + 1,
            ours_end: o.end,
            theirs_start: t.start + 1,
            theirs_end: t.end,
            base_snippet: base[c.base].join("\n"),
            ours_snippet: our_lines.join("\n"),
            theirs_snippet: their_lines.join("\n"),
        });
    }
    lines.extend(borrowed(&base[pos..]));

    match conflicts.is_empty() {
        true => MergeOutcome::Clean(lines),
        false => MergeOutcome::Conflicted { lines, conflicts },
    }
}

/// `bytes` as text, if they look like it (valid UTF-8 with no NUL bytes).
pub fn as_text(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
}

/// Split file content into lines in a way that round-trips exactly when
/// joined with `\n`. Borrows from `content` — no allocations.
pub fn split_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        Vec::new()
    } else {
        content.split('\n').collect()
    }
}

#[cfg(test)]
mod tests;
