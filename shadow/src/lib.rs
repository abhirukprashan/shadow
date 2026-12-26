// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Shadow: isolated workspaces for people and agents, merged back safely.
//!
//! - [`cli`]: the commands
//! - [`mcp`]: the same commands as an MCP server
//! - [`engine`]: workspaces, tasks, checkpoints and undo
//! - [`merger`]: merge, revert and sync
//! - [`storage`]: the metadata database
//! - [`co_w`]: copying trees, sharing blocks where the filesystem can
//! - [`utils`]: files and processes

#![cfg_attr(
    test,
    allow(clippy::disallowed_methods, reason = "tests make their own files")
)]

pub mod cli;
pub mod co_w;
pub mod engine;
pub mod mcp;
pub mod merger;
pub mod storage;
pub mod utils;
