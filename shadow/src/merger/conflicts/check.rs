// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! `--check`: a command that must pass on the merged result before it is applied.

use super::*;
use std::process::Command;

use crate::storage::models::TaskState;
use crate::utils::process::{Limits, run_command};

/// Characters of a check's output that are kept.
const OUTPUT_KEPT: usize = 4000;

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

/// A check that stopped a merge before anything was applied.
#[derive(Debug)]
pub struct CheckStopped {
    message: String,
    /// Something moved while it ran, so checking again may pass.
    pub(super) changed: bool,
}

impl CheckStopped {
    pub fn stop(message: String) -> anyhow::Error {
        Self {
            message,
            changed: false,
        }
        .into()
    }

    pub(super) fn changed(message: String) -> anyhow::Error {
        Self {
            message,
            changed: true,
        }
        .into()
    }
}

impl std::fmt::Display for CheckStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CheckStopped {}

/// What a check covers. If any of it changes meanwhile, the result says nothing.
#[derive(PartialEq)]
struct Inputs {
    sources: Vec<Manifest>,
    root: Manifest,
    states: Vec<(Uuid, Option<TaskState>)>,
}

impl Inputs {
    fn read(engine: &Engine, sources: &[&Workspace]) -> Result<Self> {
        // By id: a revert copy is internal, so `find` would not see it.
        let mut all = engine.db().workspaces()?;
        all.retain(|w| sources.iter().any(|source| source.id == w.id));
        Ok(Self {
            root: snapshot::compute(engine.root())?,
            sources: sources
                .iter()
                .map(|ws| snapshot::compute(Path::new(&ws.path)))
                .collect::<Result<_>>()?,
            states: all.iter().map(|w| (w.id, w.state)).collect(),
        })
    }
}

impl Check<'_> {
    /// Run on the staged merge; an error if what it merges changed meanwhile.
    pub(super) fn run(
        &self,
        engine: &Engine,
        sources: &[&Workspace],
        staged: &Staged,
    ) -> Result<CheckResult> {
        let before = Inputs::read(engine, sources)?;
        let result = self
            .run_in_copy(engine, &sources[0].name, staged)
            .map_err(|e| CheckStopped::stop(format!("{e:#}")))?;
        if !result.passed {
            return Ok(result);
        }

        // The database was let go during the check: other agents may have acted.
        let after = Inputs::read(engine, sources)?;
        if after == before {
            return Ok(result);
        }
        let _ = fs::remove_dir_all(&staged.dir);
        let mut pairs = before.sources.iter().zip(&after.sources);
        Err(CheckStopped::changed(
            match pairs.position(|(b, a)| b != a) {
                Some(i) => format!("'{}' changed during the check", sources[i].name),
                None => "project changed during the check".to_string(),
            },
        ))
    }

    /// Run in a copy of the project that has the staged merge applied.
    fn run_in_copy(&self, engine: &Engine, label: &str, staged: &Staged) -> Result<CheckResult> {
        let name = format!(
            "check-{}-{}",
            &label[..label.len().min(40)],
            &Uuid::new_v4().simple().to_string()[..8]
        );
        let details = Details {
            internal: true,
            ..Details::default()
        };
        let copy = engine.create_unrecorded(&name, None, &details, |path| {
            // Moves a copy: the staged files are still needed when the merge is applied.
            let spare = Staged {
                dir: path.join(".shadow-staging"),
                ..staged.clone()
            };
            for rel in &spare.writes {
                snapshot::copy_path(&staged.dir, &spare.dir, rel)
                    .with_context(|| format!("copying '{rel}' for the check"))?;
            }
            spare.apply(path)?;
            let _ = fs::remove_dir_all(&spare.dir);
            Ok(())
        })?;
        let result = self.run_in(engine, Path::new(&copy.path));
        // Removed whatever the check did: its copy is not work to undo.
        let removed = engine.discard(&copy);
        let result = result?;
        removed?;
        Ok(result)
    }

    fn run_in(&self, engine: &Engine, dir: &Path) -> Result<CheckResult> {
        let _alive = Heartbeat::new(dir).start_refresher();
        // Other agents keep working while the check runs.
        engine.db().release()?;
        let (shell, flag) = match cfg!(windows) {
            true => ("cmd", "/C"),
            false => ("sh", "-c"),
        };
        let mut command = Command::new(shell);
        command.args([flag, self.command]).current_dir(dir);
        let limits = Limits {
            time: Some(self.timeout),
            keep: Some(OUTPUT_KEPT),
            watch: None,
        };
        let done = run_command(&mut command, self.command, &limits)
            .with_context(|| format!("failed to run check `{}`", self.command))?;
        let output = format!("{}{}", done.out.text, done.err.text);
        let cut = output.chars().count().saturating_sub(OUTPUT_KEPT);
        Ok(CheckResult {
            command: self.command.to_string(),
            exit_code: done.code(),
            output: output.chars().skip(cut).collect(),
            passed: done.code() == 0,
        })
    }
}
