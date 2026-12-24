// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Workspace liveness tracking via timestamp heartbeats.
//!
//! Raw OS PIDs are deliberately avoided (PID-reuse traps). Instead each active
//! workspace owns a `.shadow-lock` file whose fresh timestamp marks it alive.
//! A stale heartbeat means nobody has used the workspace for a while.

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

/// Name of the per-workspace liveness file.
pub const LOCK_FILE: &str = ".shadow-lock";

/// Reader/writer for a single workspace's heartbeat file.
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

    /// Refresh the heartbeat for this workspace.
    ///
    /// The parent directory is expected to exist (it is created with the
    /// workspace); resurrecting a deleted directory here would defeat the
    /// reconciler, so no `create_dir_all` is performed.
    pub fn write(&self) -> Result<()> {
        let data = HeartbeatData {
            timestamp: Utc::now(),
        };
        write_atomic(&self.path, &serde_json::to_vec(&data)?)?;
        Ok(())
    }

    /// Whether the heartbeat exists and is younger than [`heartbeat_ttl`].
    pub fn is_alive(&self) -> bool {
        self.last_timestamp()
            .map(|ts| {
                Utc::now().signed_duration_since(ts).num_seconds()
                    < heartbeat_ttl().as_secs() as i64
            })
            .unwrap_or(false)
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

    /// Start a background thread that refreshes this heartbeat every
    /// [`heartbeat_interval`] until the returned guard is dropped.
    ///
    /// Used around long-running operations (`checkout` subshells, `exec`
    /// commands) so workspaces in active use never look idle, no matter
    /// how long the command runs.
    pub fn start_refresher(self) -> HeartbeatGuard {
        // Beat immediately so liveness starts fresh even for short commands.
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

/// Stops the [`Heartbeat::start_refresher`] thread on drop, without waiting
/// for its interval.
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
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn fresh_heartbeat_is_alive() {
        let dir = tempdir().unwrap();
        let hb = Heartbeat::new(dir.path());
        hb.write().unwrap();
        assert!(hb.is_alive());
        assert!(hb.last_timestamp().is_some());
    }

    #[test]
    fn an_empty_heartbeat_counts_by_its_modified_time() {
        let dir = tempdir().unwrap();
        let hb = Heartbeat::new(dir.path());
        fs::write(&hb.path, b"").unwrap();
        assert!(hb.is_alive());
    }

    #[test]
    fn missing_heartbeat_is_dead() {
        let dir = tempdir().unwrap();
        let hb = Heartbeat::new(dir.path());
        assert!(!hb.is_alive());
    }

    #[test]
    fn refresher_keeps_heartbeat_alive_and_stops_promptly() {
        let dir = tempdir().unwrap();
        let hb = Heartbeat::new(dir.path());
        let guard = hb.clone().start_refresher();
        assert!(hb.is_alive());
        // Drop must return quickly (well under the interval).
        let started = std::time::Instant::now();
        drop(guard);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
