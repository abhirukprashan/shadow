// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! What becomes of one path: keep a side, or merge the content line by line.

use super::*;

/// What to do with a single path.
pub(super) enum Decision {
    Write(Content),
    Delete,
    Conflict {
        hunks: Vec<ConflictHunk>,
        /// The file to resolve, when there is one.
        file: Option<Blob>,
        fingerprint: String,
    },
}

/// What a merge writes: bytes it built, or a file to copy without loading it.
pub(super) enum Content {
    Bytes(Blob),
    File {
        source: PathBuf,
        entry: FileEntry,
        mode: u32,
    },
}

impl Content {
    /// The whole content, for when it must be merged line by line.
    pub fn read(&self) -> Result<Blob> {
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
    pub fn write(&self, dir: &Path, rel: &str) -> Result<()> {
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
            #[expect(clippy::disallowed_methods, reason = "a failed reflink leaves a file")]
            let mut output = fs::File::create(&path)?;
            std::io::copy(&mut input, &mut output)?;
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

/// The mode of a merged file: `mode`, with the executable bit that `kind` asks for.
fn merged_mode(kind: Kind, mode: u32) -> u32 {
    match kind {
        Kind::Executable => mode | ((mode & 0o444) >> 2),
        Kind::File | Kind::Symlink => mode & !0o111,
    }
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

/// `Some(true)` if every line ends in CRLF, `Some(false)` if none does, else `None` (mixed).
fn crlf(text: &str) -> Option<bool> {
    let (crlf, lf) = (text.matches("\r\n").count(), text.matches('\n').count());
    (crlf == 0 || crlf == lf).then_some(crlf > 0)
}

/// `ours` with the line endings of `theirs`, when only the workspace changed them.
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

/// The names of the two sides, as the conflict markers show them.
#[derive(Clone, Copy)]
pub(super) struct Labels<'a> {
    pub ours: &'a str,
    pub theirs: &'a str,
}

impl Labels<'_> {
    /// Whether `bytes` still has a marker line that shadow wrote for these names.
    pub fn marked(self, bytes: &[u8]) -> bool {
        let start = format!("<<<<<<< {}", self.ours);
        let end = format!(">>>>>>> {}", self.theirs);
        bytes.split(|b| *b == b'\n').any(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            line == start.as_bytes() || line == end.as_bytes()
        })
    }
}

/// The three versions of a path; none where it does not exist.
pub(super) struct Versions {
    pub base: Option<Blob>,
    pub ours: Option<Blob>,
    pub theirs: Option<Blob>,
}

impl Versions {
    pub fn merge(self, labels: Labels, fingerprint: String) -> Decision {
        let Some(choice) = pick(&self.base, &self.ours, &self.theirs) else {
            return self.combine(labels, fingerprint);
        };
        match choice {
            None => Decision::Delete,
            Some(blob) => {
                let bytes = self.restyled().unwrap_or_else(|| blob.bytes.clone());
                Decision::Write(Content::Bytes(self.blob(blob.kind, bytes)))
            }
        }
    }

    /// Both sides changed it, differently.
    fn combine(self, labels: Labels, fingerprint: String) -> Decision {
        let (file, hunks) = match self.merge_content(labels) {
            Some((blob, hunks)) if hunks.is_empty() => {
                return Decision::Write(Content::Bytes(blob));
            }
            Some((blob, hunks)) => (Some(blob), hunks),
            // Nothing to combine line by line: keep our version for inspection.
            None => (self.ours, binary_hunks()),
        };
        Decision::Conflict {
            hunks,
            file,
            fingerprint,
        }
    }

    /// Merge the content and the executable bit of plain files, each on its own. A file
    /// that both sides added has an empty base.
    fn merge_content(&self, labels: Labels) -> Option<(Blob, Vec<ConflictHunk>)> {
        let (ours, theirs) = (self.ours.as_ref()?, self.theirs.as_ref()?);
        let (base_kind, base) = match &self.base {
            Some(base) => (base.kind, &base.bytes[..]),
            None => (Kind::File, &[][..]),
        };
        if [base_kind, ours.kind, theirs.kind].contains(&Kind::Symlink) {
            return None;
        }
        let (bytes, hunks) = match pick(base, &ours.bytes[..], &theirs.bytes[..]) {
            Some(bytes) => (bytes.to_vec(), Vec::new()),
            None => merge_text([base, &ours.bytes, &theirs.bytes], labels)?,
        };
        let kind = pick(base_kind, ours.kind, theirs.kind).unwrap_or(ours.kind);
        Some((self.blob(kind, bytes), hunks))
    }

    /// Our file with the project's line endings, when only we changed it.
    fn restyled(&self) -> Option<Vec<u8>> {
        let (base, ours, theirs) = (
            self.base.as_ref()?,
            self.ours.as_ref()?,
            self.theirs.as_ref()?,
        );
        if base.bytes != theirs.bytes {
            return None;
        }
        restyle(&ours.bytes, &base.bytes, &theirs.bytes)
    }

    /// The merged file. An existing project file keeps its own permissions, e.g. a private 0600.
    fn blob(&self, kind: Kind, bytes: Vec<u8>) -> Blob {
        let mode = [&self.theirs, &self.ours]
            .into_iter()
            .flatten()
            .find(|b| b.kind != Kind::Symlink)
            .map_or(0o644, |b| b.mode);
        Blob {
            kind,
            bytes,
            mode: merged_mode(kind, mode),
        }
    }
}

/// Merge base, ours and theirs line by line; none if one of them is not text.
fn merge_text(files: [&[u8]; 3], labels: Labels) -> Option<(Vec<u8>, Vec<ConflictHunk>)> {
    let [base, ours, theirs] = files.map(diff3::as_text);
    let texts = [base?, ours?, theirs?];

    // Files that differ in CRLF/LF only are merged as LF, then get the project's style.
    let styles = texts.map(crlf);
    let unify = styles.iter().all(Option::is_some) && styles.iter().any(|s| *s != styles[2]);
    let texts = texts.map(|text| as_lf(text, unify));
    let [base, ours, theirs] = texts.each_ref().map(|text| diff3::split_lines(text));

    let (lines, conflicts) =
        match diff3::merge_lines(&base, &ours, &theirs, labels.ours, labels.theirs) {
            MergeOutcome::Clean(lines) => (lines, Vec::new()),
            MergeOutcome::Conflicted { lines, conflicts } => (lines, conflicts),
        };
    let mut text = lines.join("\n");
    if unify && styles[2] == Some(true) {
        text = text.replace('\n', "\r\n");
    }
    Some((text.into_bytes(), conflicts))
}

pub(super) fn binary_hunks() -> Vec<ConflictHunk> {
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

/// The workspace's version of a path that only it changed. With `base_dir`, a file
/// that got other line endings there gets the project's back.
pub(super) fn take_ours(
    path: &str,
    ours: Option<&FileEntry>,
    ours_dir: &Path,
    base_dir: Option<&Path>,
    root: &Path,
) -> Result<Decision> {
    let Some(entry) = ours else {
        return Ok(Decision::Delete);
    };
    let rel = snapshot::rel_path(path);
    let source = ours_dir.join(&rel);
    let mode = snapshot::mode(root, path)?
        .or(snapshot::mode(ours_dir, path)?)
        .unwrap_or(0o644);
    let mode = merged_mode(entry.kind, mode);
    let restyled = base_dir.and_then(|base_dir| {
        restyle_files(&source, &entry.hash, &base_dir.join(&rel), &root.join(&rel))
    });
    let content = match restyled {
        Some(bytes) => Content::Bytes(Blob {
            kind: entry.kind,
            bytes,
            mode,
        }),
        None => Content::File {
            source,
            entry: entry.clone(),
            mode,
        },
    };
    Ok(Decision::Write(content))
}
