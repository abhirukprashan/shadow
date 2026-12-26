// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Which workspaces are in use: each has a lock file with a fresh timestamp.
//!
//! Not a pid, because the system reuses those.

use crate::co_w::fs_utils::write_atomic;
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

/// A heartbeat older than this marks the workspace as idle (90 s).
pub fn heartbeat_ttl() -> Duration {
    // test hook
    let secs = std::env::var("SHADOW_STALE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 3)
        .unwrap_or(90);
    Duration::from_secs(secs)
}

/// How often an owner is expected to refresh its heartbeat: a third of the TTL.
pub fn heartbeat_interval() -> Duration {
    heartbeat_ttl() / 3
}

pub const LOCK_FILE: &str = ".shadow-lock";

#[derive(Clone, Debug)]
pub struct Heartbeat {
    path: std::path::PathBuf,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HeartbeatData {
    timestamp: DateTime<Utc>,
}

impl Heartbeat {
    pub fn new(workspace: &Path) -> Self {
        Self {
            path: workspace.join(LOCK_FILE),
        }
    }

    /// Mark the workspace as in use now. The folder must exist: making it here would
    /// bring back a deleted workspace.
    pub fn write(&self) -> Result<()> {
        let data = HeartbeatData {
            timestamp: Utc::now(),
        };
        write_atomic(&self.path, &serde_json::to_vec(&data)?)?;
        Ok(())
    }

    /// Whether the heartbeat exists and is younger than [`heartbeat_ttl`].
    pub fn is_alive(&self) -> bool {
        // One from the future is alive: the clock was set back.
        self.last_timestamp().is_some_and(|at| {
            let age = Utc::now().signed_duration_since(at).to_std();
            age.map_or(true, |age| age < heartbeat_ttl())
        })
    }

    pub fn last_timestamp(&self) -> Option<DateTime<Utc>> {
        let raw = fs::read(&self.path).ok()?;
        match serde_json::from_slice::<HeartbeatData>(&raw) {
            Ok(d) => Some(d.timestamp),
            // Unparsable (e.g. read while being written): the file's own time is the next best answer.
            Err(_) => fs::metadata(&self.path)
                .and_then(|m| m.modified())
                .ok()
                .map(DateTime::<Utc>::from),
        }
    }

    /// Keep the heartbeat fresh until the guard is dropped, for commands that run long.
    pub fn start_refresher(self) -> HeartbeatGuard {
        // Now, not after the first interval: the command may be short.
        let _ = self.write();
        let (stop, stopped) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            while stopped.recv_timeout(heartbeat_interval()) == Err(RecvTimeoutError::Timeout) {
                let _ = self.write();
            }
        });
        HeartbeatGuard {
            stop: Some(stop),
            handle: Some(handle),
        }
    }
}

/// Stops the refresher at once when dropped.
pub struct HeartbeatGuard {
    stop: Option<mpsc::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests;
