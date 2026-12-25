// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 Abhiruk Perera

//! Merging workspaces into the project or each other, and back out.

pub mod conflicts;
pub mod diff3;
#[allow(clippy::module_inception)] // historical layout: merger::merger holds the primitives
pub mod merger;
