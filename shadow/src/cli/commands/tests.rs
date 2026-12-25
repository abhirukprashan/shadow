// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

use super::merge::first_marker_line;
use super::task::humanize_bytes;

#[test]
fn editor_jumps_to_the_first_marker_in_the_staged_file() {
    assert_eq!(first_marker_line("a\nb\n<<<<<<< ws\nx\n"), 3);
    assert_eq!(first_marker_line("no markers\n"), 1);
}

#[test]
fn humanize_bytes_scales() {
    assert_eq!(humanize_bytes(0), "0 B");
    assert_eq!(humanize_bytes(1023), "1023 B");
    assert_eq!(humanize_bytes(1024), "1.0 KiB");
    assert_eq!(humanize_bytes(1536), "1.5 KiB");
    assert_eq!(humanize_bytes(3 * 1024 * 1024), "3.0 MiB");
    assert_eq!(humanize_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
}
