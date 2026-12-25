// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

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
