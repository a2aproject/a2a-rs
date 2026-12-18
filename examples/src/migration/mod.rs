// Copyright AGNTCY Contributors (https://github.com/agntcy)
// Copyright A2A Contributors (https://github.com/a2aproject)
// SPDX-License-Identifier: Apache-2.0

//! The code the migration guide shows, compiled so it stays true.

pub mod executor;
pub mod handler;
pub mod push;
#[cfg(feature = "unstable-1-1")]
pub mod replicas;
pub mod store;
pub mod types;
#[cfg(feature = "unstable-1-1")]
pub mod versions;
