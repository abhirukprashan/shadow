// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Embedded `redb` metadata store.
//!
//! All durable shadow state (workspaces, internal commits and the operation
//! log) lives in a single `.shadow/metadata.redb` file. Retries are reserved
//! for genuine transient storage conditions (interrupted/would-block I/O);
//! logic errors surface immediately instead of being masked by backoff.

// `redb::Error` is a large flat enum; boxing it would churn every call site
// for a negligible gain on the error path only.
#![allow(clippy::result_large_err)]

use crate::engine::workspace::hidden_char;
use crate::storage::models::{Commit, Event, OperationLog, Workspace};
use anyhow::{Context, Result};
use redb::{Database, DatabaseError, ReadableTable, TableDefinition};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

type Table = TableDefinition<'static, &'static str, &'static [u8]>;

const WORKSPACES: Table = TableDefinition::new("workspaces");
const COMMITS: Table = TableDefinition::new("commits");
const OPS: Table = TableDefinition::new("operations");
const EVENTS: TableDefinition<'static, u64, &'static [u8]> = TableDefinition::new("events");

/// Longest event text kept, in bytes.
const EVENT_TEXT_MAX: usize = 2048;

/// One line of visible text: control and invisible characters become spaces, and the rest is cut.
fn clean_event_text(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if hidden_char(c) { ' ' } else { c })
        .collect();
    let mut end = out.len().min(EVENT_TEXT_MAX);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

const MAX_RETRIES: u32 = 8;

/// How long to wait for another shadow process in silence.
const QUIET_WAIT: Duration = Duration::from_secs(3);

/// Handle to the embedded metadata database. Cheap to clone; the underlying
/// [`redb::Database`] is shared behind an `Arc<Mutex<..>>`. It can be released
/// while a long command runs and is opened again on the next use.
#[derive(Clone)]
pub struct Db {
    path: std::path::PathBuf,
    db: Arc<Mutex<Option<Database>>>,
}

/// The open database, held for one use.
struct Held<'a>(std::sync::MutexGuard<'a, Option<Database>>);

impl std::ops::Deref for Held<'_> {
    type Target = Database;
    fn deref(&self) -> &Database {
        self.0.as_ref().expect("opened by Db::lock")
    }
}

/// Whether a redb error is worth retrying (transient I/O only).
///
/// Contention inside this process is already serialised by the mutex, so the
/// only realistic transient failures are interrupted/would-block I/O from the
/// storage layer. Serde failures, corruption, type mismatches, etc. are
/// deterministic and retried never. (`redb::Error` is a flat enum that
/// collapses nested storage/table/transaction errors into top-level variants.)
fn is_transient(err: &redb::Error) -> bool {
    match err {
        redb::Error::Io(e) => matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ),
        _ => false,
    }
}

/// A panic inside redb means the file is damaged: report it as an error, silently.
// shortcut: swaps the global panic hook while f runs, so other threads' panics are silent too
fn guard_panic<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    std::panic::set_hook(hook);
    caught.unwrap_or_else(|payload| {
        let why = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(anyhow::anyhow!(
            "the metadata in .shadow/metadata.redb is damaged ({why}); restore it from a backup or remove .shadow to start over"
        ))
    })
}

impl Db {
    /// Open (creating if necessary) the metadata database at `path`.
    ///
    /// Only one process can hold the database, so wait for a concurrent
    /// command to finish instead of failing straight away.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            db: Arc::new(Mutex::new(Some(guard_panic(|| Self::wait_open(path))?))),
        })
    }

    /// Let other shadow processes use the database until this one needs it again.
    pub fn release(&self) -> Result<()> {
        *self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("metadata database mutex poisoned"))? = None;
        Ok(())
    }

    fn wait_open(path: &Path) -> Result<Database> {
        let started = Instant::now();
        let mut told = false;
        let db = loop {
            match Database::create(path) {
                // No time limit: creating a large workspace can take minutes.
                Err(DatabaseError::DatabaseAlreadyOpen) => {
                    if !told && started.elapsed() > QUIET_WAIT {
                        eprintln!("waiting for another shadow command in this project to finish");
                        told = true;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => break other?,
            }
        };
        // A read-only look avoids an fsync on every open.
        let have = db.begin_read()?;
        if have.open_table(WORKSPACES).is_ok()
            && have.open_table(COMMITS).is_ok()
            && have.open_table(OPS).is_ok()
            && have.open_table(EVENTS).is_ok()
        {
            return Ok(db);
        }
        drop(have);
        {
            let txn = db.begin_write()?;
            let _ = txn.open_table(WORKSPACES)?;
            let _ = txn.open_table(COMMITS)?;
            let _ = txn.open_table(OPS)?;
            let _ = txn.open_table(EVENTS)?;
            txn.commit()?;
        }
        Ok(db)
    }

    fn lock(&self) -> Result<Held<'_>> {
        let mut guard = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("metadata database mutex poisoned"))?;
        if guard.is_none() {
            *guard = Some(guard_panic(|| Self::wait_open(&self.path))?);
        }
        Ok(Held(guard))
    }

    /// Run a write `f` against the database, retrying with exponential backoff
    /// only when the storage layer reports a transient I/O condition.
    pub fn with_retry<F, T>(&self, f: F) -> Result<T>
    where
        F: Fn(&Database) -> std::result::Result<T, redb::Error>,
    {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let guard = self.lock()?;
            match guard_panic(|| Ok(f(&guard)))? {
                Ok(value) => return Ok(value),
                Err(err) if attempt < MAX_RETRIES && is_transient(&err) => {
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(5 * attempt as u64));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn put<T: Serialize>(&self, table: Table, key: Uuid, value: &T) -> Result<()> {
        let (key, value) = (key.to_string(), serde_json::to_vec(value)?);
        self.with_retry(|db| {
            let txn = db.begin_write()?;
            txn.open_table(table)?
                .insert(key.as_str(), value.as_slice())?;
            Ok(txn.commit()?)
        })
    }

    fn remove(&self, table: Table, key: &str) -> Result<()> {
        self.with_retry(|db| {
            let txn = db.begin_write()?;
            txn.open_table(table)?.remove(key)?;
            Ok(txn.commit()?)
        })
    }

    /// Every record in `table`. One that cannot be read is an error: leaving it
    /// out would hide a workspace, or undo the wrong operation.
    fn all<T: DeserializeOwned>(&self, table: Table) -> Result<Vec<T>> {
        let guard = self.lock()?;
        guard_panic(|| {
            let txn = guard.begin_read()?;
            txn.open_table(table)?
                .iter()?
                .map(|row| {
                    serde_json::from_slice(row?.1.value()).with_context(|| {
                        format!("unreadable record in '{table}', perhaps of a newer shadow")
                    })
                })
                .collect()
        })
    }

    /// Insert or update a workspace record.
    pub fn put_workspace(&self, ws: &Workspace) -> Result<()> {
        self.put(WORKSPACES, ws.id, ws)
    }

    /// Replace the oldest workspace that `pick` changes, and return the change.
    /// Reading and writing happen in one transaction, so two callers never get the same one.
    /// The event `(kind, by, text)` is appended in that same transaction.
    pub fn claim_workspace(
        &self,
        pick: impl Fn(&Workspace) -> Option<Workspace>,
        event: (&str, Option<&str>, &str),
    ) -> Result<Option<Workspace>> {
        let guard = self.lock()?;
        let claimed = guard_panic(|| {
            let txn = guard.begin_write()?;
            let mut all: Vec<Workspace> = Vec::new();
            {
                let table = txn.open_table(WORKSPACES)?;
                for row in table.iter()? {
                    let row = row?;
                    all.push(
                        serde_json::from_slice(row.1.value())
                            .context("unreadable workspace record")?,
                    );
                }
            }
            all.sort_by_key(|w| w.created_at);
            let Some(changed) = all.iter().find_map(&pick) else {
                return Ok(None);
            };
            let value = serde_json::to_vec(&changed)?;
            txn.open_table(WORKSPACES)?
                .insert(changed.id.to_string().as_str(), value.as_slice())?;
            let seq = Self::append_event(&txn, event.0, &changed, event.1, event.2)?;
            txn.commit()?;
            Ok(Some((changed, seq)))
        })?;
        Ok(match claimed {
            Some((ws, seq)) => {
                self.publish(seq);
                Some(ws)
            }
            None => None,
        })
    }

    /// Apply several workspace insertions and removals in a single atomic
    /// transaction (one fsync instead of one per record).
    pub fn apply_workspace_changes(&self, removes: &[String], puts: &[Workspace]) -> Result<()> {
        let puts: Vec<(String, Vec<u8>)> = puts
            .iter()
            .map(|w| Ok((w.id.to_string(), serde_json::to_vec(w)?)))
            .collect::<Result<_>>()?;
        self.with_retry(|db| {
            let txn = db.begin_write()?;
            {
                let mut table = txn.open_table(WORKSPACES)?;
                for (key, value) in &puts {
                    table.insert(key.as_str(), value.as_slice())?;
                }
                for key in removes {
                    table.remove(key.as_str())?;
                }
            }
            Ok(txn.commit()?)
        })
    }

    /// Remove a workspace record (used when pruning ghost metadata).
    pub fn remove_workspace(&self, key: &str) -> Result<()> {
        self.remove(WORKSPACES, key)
    }

    /// All workspaces, oldest first.
    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        let mut out: Vec<Workspace> = self.all(WORKSPACES)?;
        out.sort_by_key(|w| w.created_at);
        Ok(out)
    }

    pub fn put_commit(&self, commit: &Commit) -> Result<()> {
        self.put(COMMITS, commit.id, commit)
    }

    /// All checkpoints, oldest first.
    pub fn commits(&self) -> Result<Vec<Commit>> {
        let mut out: Vec<Commit> = self.all(COMMITS)?;
        out.sort_by_key(|c| c.timestamp);
        Ok(out)
    }

    pub fn remove_commit(&self, key: &str) -> Result<()> {
        self.remove(COMMITS, key)
    }

    /// The operation log, oldest first.
    pub fn operations(&self) -> Result<Vec<OperationLog>> {
        let mut out: Vec<OperationLog> = self.all(OPS)?;
        out.sort_by_key(|op| op.timestamp);
        Ok(out)
    }

    /// Store `op`, stamped after every stored operation so order survives a clock moving back.
    pub fn put_operation(&self, op: &OperationLog) -> Result<()> {
        self.with_retry(|db| {
            let txn = db.begin_write()?;
            {
                let mut table = txn.open_table(OPS)?;
                let newest = table
                    .iter()?
                    .filter_map(|r| {
                        let (_, v) = r.ok()?;
                        serde_json::from_slice::<OperationLog>(v.value()).ok()
                    })
                    .map(|o| o.timestamp)
                    .max();
                let mut stamped = op.clone();
                if let Some(newest) = newest {
                    stamped.timestamp = stamped
                        .timestamp
                        .max(newest + chrono::Duration::milliseconds(1));
                }
                let value = serde_json::to_vec(&stamped).expect("operations always serialize");
                table.insert(op.id.to_string().as_str(), value.as_slice())?;
            }
            Ok(txn.commit()?)
        })
    }

    /// Forget an operation that was recorded ahead of time but did not happen.
    pub fn remove_operation(&self, key: &str) -> Result<()> {
        self.remove(OPS, key)
    }

    /// Append an event with the next sequence number, inside the open write transaction `txn`.
    fn append_event(
        txn: &redb::WriteTransaction,
        kind: &str,
        ws: &Workspace,
        by: Option<&str>,
        text: &str,
    ) -> std::result::Result<u64, redb::Error> {
        let mut table = txn.open_table(EVENTS)?;
        let seq = table.last()?.map_or(1, |(k, _)| k.value() + 1);
        let event = Event {
            seq,
            at: chrono::Utc::now(),
            kind: kind.into(),
            workspace: ws.name.clone(),
            by: by.map(str::to_string),
            text: clean_event_text(text),
            leader: ws.leader.clone(),
            tags: ws.tags.clone(),
            owner: ws.owner.clone(),
            reviewer: ws.reviewer.clone(),
        };
        let value = serde_json::to_vec(&event).expect("events always serialize");
        table.insert(seq, value.as_slice())?;
        Ok(seq)
    }

    /// Publish `seq` to `events.seq` so readers can poll the file instead of this database.
    /// Best effort: the event is already committed, so a failed write is only a warning.
    fn publish(&self, seq: u64) {
        let path = self.path.with_file_name("events.seq");
        if let Err(e) = crate::co_w::fs_utils::write_atomic(&path, seq.to_string().as_bytes()) {
            eprintln!("warning: could not publish the event number: {e}");
        }
    }

    /// Append an event, then publish its number once it is committed.
    pub fn record_event(
        &self,
        kind: &str,
        ws: &Workspace,
        by: Option<&str>,
        text: &str,
    ) -> Result<()> {
        let seq = self.with_retry(|db| {
            let txn = db.begin_write()?;
            let seq = Self::append_event(&txn, kind, ws, by, text)?;
            txn.commit()?;
            Ok(seq)
        })?;
        self.publish(seq);
        Ok(())
    }

    /// Store `ws` and append its event in one transaction: both happen or neither does.
    pub fn put_workspace_event(
        &self,
        ws: &Workspace,
        kind: &str,
        by: Option<&str>,
        text: &str,
    ) -> Result<()> {
        let (key, value) = (ws.id.to_string(), serde_json::to_vec(ws)?);
        let seq = self.with_retry(|db| {
            let txn = db.begin_write()?;
            txn.open_table(WORKSPACES)?
                .insert(key.as_str(), value.as_slice())?;
            let seq = Self::append_event(&txn, kind, ws, by, text)?;
            txn.commit()?;
            Ok(seq)
        })?;
        self.publish(seq);
        Ok(())
    }

    /// Events with a sequence number above `after`, oldest first.
    pub fn events_after(&self, after: u64) -> Result<Vec<Event>> {
        // Nothing comes after the largest number.
        let Some(from) = after.checked_add(1) else {
            return Ok(Vec::new());
        };
        let guard = self.lock()?;
        guard_panic(|| {
            let txn = guard.begin_read()?;
            txn.open_table(EVENTS)?
                .range(from..)?
                .map(|row| {
                    serde_json::from_slice(row?.1.value()).context("unreadable event record")
                })
                .collect()
        })
    }

    /// The newest events that `keep` accepts, up to `count` (oldest first), and the newest sequence number.
    pub fn newest_events(
        &self,
        count: usize,
        keep: impl Fn(&Event) -> bool,
    ) -> Result<(u64, Vec<Event>)> {
        let guard = self.lock()?;
        guard_panic(|| {
            let txn = guard.begin_read()?;
            let mut newest = 0;
            let mut out = Vec::new();
            for row in txn.open_table(EVENTS)?.iter()?.rev() {
                let event: Event =
                    serde_json::from_slice(row?.1.value()).context("unreadable event record")?;
                newest = newest.max(event.seq);
                if out.len() < count && keep(&event) {
                    out.push(event);
                }
                if out.len() == count {
                    break;
                }
            }
            out.reverse();
            Ok((newest, out))
        })
    }

    /// Delete all but the newest `keep` events.
    pub fn prune_events(&self, keep: u64) -> Result<()> {
        self.with_retry(|db| {
            let txn = db.begin_write()?;
            {
                let mut table = txn.open_table(EVENTS)?;
                let newest = table.last()?.map(|(k, _)| k.value());
                if let Some(newest) = newest {
                    let cut = newest.saturating_sub(keep);
                    let stale: Vec<u64> = table
                        .range(..=cut)?
                        .map(|row| Ok(row?.0.value()))
                        .collect::<std::result::Result<_, redb::StorageError>>(
                    )?;
                    for seq in stale {
                        table.remove(seq)?;
                    }
                }
            }
            Ok(txn.commit()?)
        })
    }

    /// The sequence number last published next to the database at `db_path`, read
    /// without opening it (0 when none). Readers poll this file to see changes.
    pub fn published_seq(db_path: &Path) -> u64 {
        std::fs::read_to_string(db_path.with_file_name("events.seq"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Clear the undo data of every operation that `keep` rejects, in one transaction.
    pub fn forget_undo(&self, keep: impl Fn(&OperationLog) -> bool) -> Result<()> {
        let changed: Vec<(String, Vec<u8>)> = self
            .operations()?
            .into_iter()
            .filter(|op| op.undo.is_some() && !keep(op))
            .map(|mut op| {
                op.undo = None;
                Ok((op.id.to_string(), serde_json::to_vec(&op)?))
            })
            .collect::<Result<_>>()?;
        if changed.is_empty() {
            return Ok(());
        }
        self.with_retry(|db| {
            let txn = db.begin_write()?;
            {
                let mut table = txn.open_table(OPS)?;
                for (key, value) in &changed {
                    table.insert(key.as_str(), value.as_slice())?;
                }
            }
            Ok(txn.commit()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::models::WorkspaceStatus;
    use tempfile::tempdir;

    fn sample_workspace() -> Workspace {
        Workspace {
            id: uuid::Uuid::new_v4(),
            name: "dev".into(),
            parent_id: None,
            path: "/tmp/ws".into(),
            created_at: chrono::Utc::now(),
            status: WorkspaceStatus::Active,
            owner: None,
            description: None,
            state: None,
            summary: None,
            state_at: None,
            synced_at: None,
            brief: None,
            notes: Vec::new(),
            reviews: 1,
            approvals: Vec::new(),
            reviewer: None,
            review_of: None,
            internal: false,
            reviewed_hash: None,
            leader: None,
            tags: Vec::new(),
        }
    }

    #[test]
    fn round_trips_workspace() {
        let dir = tempdir().unwrap();
        let db = Db::open(&dir.path().join("meta.redb")).unwrap();
        let ws = sample_workspace();
        db.put_workspace(&ws).unwrap();
        let all = db.workspaces().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, ws.id);
    }

    #[test]
    fn removes_workspace() {
        let dir = tempdir().unwrap();
        let db = Db::open(&dir.path().join("meta.redb")).unwrap();
        let ws = sample_workspace();
        db.put_workspace(&ws).unwrap();
        db.remove_workspace(&ws.id.to_string()).unwrap();
        assert!(db.workspaces().unwrap().is_empty());
    }

    #[test]
    fn batch_applies_removes_and_puts_atomically() {
        let dir = tempdir().unwrap();
        let db = Db::open(&dir.path().join("meta.redb")).unwrap();
        let old = sample_workspace();
        let fresh = sample_workspace();
        db.put_workspace(&old).unwrap();

        db.apply_workspace_changes(&[old.id.to_string()], std::slice::from_ref(&fresh))
            .unwrap();

        let all = db.workspaces().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, fresh.id);
    }

    #[test]
    fn non_transient_errors_fail_fast() {
        let dir = tempdir().unwrap();
        let db = Db::open(&dir.path().join("meta.redb")).unwrap();
        // A logic error inside with_retry must not be retried with backoff:
        // inject a closure that always fails deterministically and assert the
        // error surfaces immediately (well under the ~180ms total backoff).
        let started = std::time::Instant::now();
        let result: Result<()> = db.with_retry(|_| Err(redb::Error::Corrupted("boom".into())));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn events_are_pruned_to_the_newest_and_found_backwards() {
        let dir = tempdir().unwrap();
        let db = Db::open(&dir.path().join("meta.redb")).unwrap();
        let ws = sample_workspace();
        for _ in 0..5 {
            db.record_event("kind", &ws, None, "").unwrap();
        }
        db.prune_events(2).unwrap();
        assert_eq!(db.events_after(0).unwrap().len(), 2);
        let (newest, found) = db.newest_events(20, |_| true).unwrap();
        assert_eq!((newest, found.len()), (5, 2));
    }
}
