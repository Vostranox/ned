// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git engine with one actor per worktree. Buffers and Lua use [`RepoHandle`].
//! Actors run on the services runtime. The CPU pool handles blocking reads and query parsing.

pub mod blobs;
pub mod checkpoint;
pub mod cli;
pub mod diff_model;
pub mod eol;
pub mod error;
pub mod gix_reads;
pub mod gutter;
pub mod ops;
pub mod parse;
pub mod patch;
pub mod programs;
pub mod remote;
pub mod repo;
pub mod service;
pub mod worktree;

pub use error::{GitError, PatchError};
pub use ops::{ApplyArgs, Editor, NetworkOp, ProgressFn, WriteOp, WriteOutcome};
pub use patch::PatchBuilder;
pub use programs::{NoTrust, ProgramTrust, Programs};
pub use repo::{
    EditorSession, EditorWait, Interest, RepoEvent, RepoHandle, RepoPaths, RepoSnapshot, RepoStats, Scopes,
};
pub use service::{GitConfig, GitDeps, GitService};
