// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Running the shadow CLI for a tool call.

use std::fmt::Display;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use super::tools::Role;
use crate::utils::process::kill_tree;

const CAP: usize = 30 * 1024;

/// The text of a tool result, or of its failure.
pub(super) type Reply = Result<String, String>;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Who the session is, fixed at start; every CLI call carries it.
#[derive(Clone)]
pub(super) struct Who {
    pub role: Role,
    pub agent: String,
    pub tags: Vec<String>,
    pub exe: PathBuf,
    pub root: PathBuf,
    pub kids: Arc<Kids>,
}

impl Who {
    pub fn call(&self, sub: &str) -> Call<'_> {
        let call = Call::new(self, sub).arg("--agent").arg(&self.agent);
        match self.role {
            Role::Chief => call.arg("--chief"),
            Role::Lead | Role::Worker | Role::Reviewer => call,
        }
    }

    /// Leads see the events of their tasks, the chief all of them, others their own.
    pub fn events(&self, since: Option<u64>) -> Call<'_> {
        let call = match self.role {
            Role::Lead => Call::new(self, "events").arg("--leader").arg(&self.agent),
            Role::Chief => Call::new(self, "events"),
            Role::Worker | Role::Reviewer => self.call("events"),
        };
        call.set_some("since", since)
    }
}

/// One run of the CLI. User values go after `--`, so that none is read as a flag.
pub(super) struct Call<'w> {
    who: &'w Who,
    args: Vec<String>,
    values: Vec<String>,
}

impl<'w> Call<'w> {
    fn new(who: &'w Who, sub: &str) -> Self {
        Call {
            who,
            args: vec![sub.into(), "--json".into()],
            values: vec![],
        }
    }

    pub fn arg(mut self, arg: &str) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn set(self, option: &str, value: impl Display) -> Self {
        self.arg(&format!("--{option}={value}"))
    }

    pub fn set_some(self, option: &str, value: Option<impl Display>) -> Self {
        match value {
            Some(value) => self.set(option, value),
            None => self,
        }
    }

    pub fn value(self, value: &str) -> Self {
        self.values([value])
    }

    pub fn values<'a>(mut self, values: impl IntoIterator<Item = &'a str>) -> Self {
        self.values.extend(values.into_iter().map(String::from));
        self
    }

    /// Ask for text instead of JSON.
    pub fn text(mut self) -> Self {
        self.args.retain(|arg| arg != "--json");
        self
    }

    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.who.exe);
        cmd.args(&self.args)
            .current_dir(&self.who.root)
            .env_remove("SHADOW_CHIEF")
            .env_remove("SHADOW_AGENT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if !self.values.is_empty() {
            cmd.arg("--").args(&self.values);
        }
        cmd
    }

    pub fn run(self) -> Run {
        let output = match self.who.kids.output(self.command().stderr(Stdio::piped())) {
            Ok(output) => output,
            Err(e) => {
                return Run {
                    ok: false,
                    stdout: String::new(),
                    text: e.to_string(),
                };
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string();
        let stderr = String::from_utf8_lossy(&output.stderr)
            .trim_end()
            .to_string();
        let ok = output.status.success();
        let text = if ok || stderr.is_empty() {
            stdout.clone()
        } else {
            format!("{stdout}\n{stderr}")
        };
        Run { ok, stdout, text }
    }

    pub fn reply(self) -> Reply {
        self.run().reply()
    }
}

/// What a run of the CLI gave: `text` is its output, with the errors of a failed one.
pub(super) struct Run {
    pub ok: bool,
    pub stdout: String,
    pub text: String,
}

impl Run {
    /// Its answer; none when it failed without one.
    pub fn json<T: DeserializeOwned>(&self) -> Option<T> {
        serde_json::from_str(&self.stdout).ok()
    }

    pub fn reply(self) -> Reply {
        let text = cap(self.text, false);
        if self.ok { Ok(text) } else { Err(text) }
    }

    /// Like [`Run::reply`], but long output keeps its end too, where tests report.
    pub fn reply_with_tail(self) -> Reply {
        let text = cap(self.text, true);
        if self.ok { Ok(text) } else { Err(text) }
    }
}

/// The CLI children running now.
#[derive(Default)]
pub(super) struct Kids(Mutex<KidsState>);

#[derive(Default)]
struct KidsState {
    pids: Vec<u32>,
    /// The stop flag of the running call: once set, no new child starts.
    running: Option<Arc<AtomicBool>>,
    /// The server stops: no call may start a child any more.
    closing: bool,
}

impl Kids {
    /// Start a new call: its children may run only while `stop` is not set.
    pub fn begin(&self, stop: Arc<AtomicBool>) {
        lock(&self.0).running = Some(stop);
    }

    /// Stop a call: its children are killed, and no later child of it may start.
    pub fn stop(&self, stop: &Arc<AtomicBool>) {
        let kids = lock(&self.0);
        stop.store(true, Ordering::SeqCst);
        // The children belong to the running call; a queued one has none.
        if kids.running.as_ref().is_some_and(|r| Arc::ptr_eq(r, stop)) {
            for pid in &kids.pids {
                kill_tree(*pid, true);
            }
        }
    }

    /// Start no more children, and kill those that do not finish within `grace`.
    pub fn close(&self, grace: Duration) {
        lock(&self.0).closing = true;
        let start = Instant::now();
        while !lock(&self.0).pids.is_empty() && start.elapsed() < grace {
            std::thread::sleep(Duration::from_millis(20));
        }
        let left = lock(&self.0).pids.clone();
        for pid in left {
            kill_tree(pid, true);
        }
    }

    fn output(&self, cmd: &mut Command) -> io::Result<std::process::Output> {
        let failed = |e| io::Error::other(format!("could not run shadow: {e}"));
        // Own group, so a kill of the group also stops what the child started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(cmd, 0);
        let child = {
            let mut kids = lock(&self.0);
            let stopped = kids
                .running
                .as_ref()
                .is_some_and(|s| s.load(Ordering::SeqCst));
            if kids.closing || stopped {
                return Err(io::Error::other(
                    "not run: the call timed out or the server is stopping",
                ));
            }
            let child = cmd.spawn().map_err(failed)?;
            kids.pids.push(child.id());
            child
        };
        let pid = child.id();
        let output = child.wait_with_output();
        lock(&self.0).pids.retain(|p| *p != pid);
        output.map_err(failed)
    }
}

/// Cuts `s` to about CAP bytes: the head only, or the head and the tail.
fn cap(s: String, keep_tail: bool) -> String {
    if s.len() <= CAP {
        return s;
    }
    let (head, rest) = split(&s, if keep_tail { CAP / 2 } else { CAP });
    if !keep_tail {
        return format!("{head}\n...truncated, {} more bytes", rest.len());
    }
    let (cut, tail) = split(rest, rest.len() - CAP / 2);
    format!("{head}\n...truncated, {} more bytes\n{tail}", cut.len())
}

/// Splits `s` at byte `at`, or just before the character that is there.
fn split(s: &str, mut at: usize) -> (&str, &str) {
    while !s.is_char_boundary(at) {
        at -= 1;
    }
    s.split_at(at)
}
