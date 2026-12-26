// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::*;

/// On unix, 0 and the ids that turn negative stand for whole groups of processes.
#[test]
fn only_a_single_process_is_alive() {
    assert!(alive(std::process::id()));
    assert!(!alive(0) && !alive(u32::MAX));
}
