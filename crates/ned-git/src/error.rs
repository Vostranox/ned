// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::PathBuf;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use ned_proc::{ExitStatus, JobError};
use tokio_util::bytes::Bytes;

use crate::blobs::MAX_BLOB;
use crate::cli::version::GitVersion;
use crate::parse::quoted_path::RepoPath;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GitError {
    #[error("{} is not inside a git repository", .0.display())]
    NotARepository(PathBuf),
    #[error(transparent)]
    Job(#[from] JobError),
    #[error("git {command}: {message}")]
    Failed {
        command: Arc<str>,
        status: ExitStatus,
        message: Arc<str>,
        /// `git commit` reports an empty commit on stdout.
        stdout: Bytes,
        stderr: Bytes,
    },
    /// The retry period expired. ned never removes another process's lock.
    #[error("the repository is busy: {} is held by another git process", .lock.display())]
    Busy { lock: PathBuf },
    /// The index entry changed since the write was prepared. The write never ran.
    #[error("The index changed meanwhile; try again")]
    IndexMoved,
    /// The path's blob at `HEAD` changed, so the write never ran.
    #[error("HEAD changed meanwhile; try again")]
    HeadMoved,
    /// The precondition in [`WriteOp::only_if`](crate::ops::WriteOp::only_if) failed before Git ran.
    #[error("{0}")]
    Changed(Arc<str>),
    #[error("cancelled")]
    Cancelled,
    /// A running git command was stopped. Keep its last output for the process buffer.
    #[error("stopped")]
    Stopped {
        stdout: Bytes,
        stderr: Bytes,
        /// Recovery advice about possible stale locks or a partially completed stash.
        locks: Option<Arc<str>>,
    },
    /// Git aborted after ned's editor signalled [`EDITOR_CANCELLED`](crate::ops::EDITOR_CANCELLED).
    #[error("Canceled by user")]
    EditCancelled {
        command: Arc<str>,
        status: ExitStatus,
        stdout: Bytes,
        stderr: Bytes,
    },
    #[error("unexpected output of git {command}: {message}")]
    Parse { command: Arc<str>, message: Arc<str> },
    #[error("cannot read the repository: {0}")]
    Repository(Arc<str>),
    #[error("the stored file has {size} bytes (limit {MAX_BLOB} bytes)")]
    BlobTooLarge { size: usize },
    #[error("{message}")]
    Io { kind: ErrorKind, message: Arc<str> },
    #[error("the git engine stopped")]
    Closed,
    #[error(
        "git {found} is older than ned needs ({}): upgrade Git on this host and restart ned",
        GitVersion::MINIMUM
    )]
    TooOld { found: GitVersion },
    #[error("not run without trust: {names}, named only by the repository itself (project.review_trust)")]
    Untrusted {
        /// The settings that name it (`filter.x.clean, filter.x.smudge`).
        names: Arc<str>,
    },
    #[error(transparent)]
    Patch(#[from] PatchError),
}

impl From<ned_base::Cancelled> for GitError {
    fn from(_: ned_base::Cancelled) -> Self {
        Self::Cancelled
    }
}

impl GitError {
    pub(crate) fn repository(err: impl std::fmt::Display) -> Self {
        GitError::Repository(err.to_string().into())
    }

    pub(crate) fn io(path: &std::path::Path, err: &std::io::Error) -> Self {
        GitError::Io {
            kind: ErrorKind::of_io(err),
            message: format!("{}: {err}", path.display()).into(),
        }
    }

    pub(crate) fn parse(command: &str, message: impl Into<Arc<str>>) -> Self {
        GitError::Parse {
            command: command.into(),
            message: message.into(),
        }
    }
}

impl Kinded for GitError {
    fn kind(&self) -> ErrorKind {
        match self {
            GitError::NotARepository(_) => ErrorKind::NotFound,
            GitError::Job(err) => err.kind(),
            GitError::Failed { .. } | GitError::Repository(_) => ErrorKind::Io,
            GitError::BlobTooLarge { .. } => ErrorKind::TooLarge,
            GitError::Busy { .. } | GitError::IndexMoved | GitError::HeadMoved => ErrorKind::Busy,
            GitError::Changed(_) => ErrorKind::Conflict,
            GitError::Cancelled | GitError::Stopped { .. } | GitError::EditCancelled { .. } => {
                ErrorKind::Cancelled
            }
            GitError::Parse { .. } => ErrorKind::Protocol,
            GitError::Io { kind, .. } => *kind,
            GitError::Closed => ErrorKind::Internal,
            GitError::TooOld { .. } => ErrorKind::Unsupported,
            GitError::Untrusted { .. } => ErrorKind::PermissionDenied,
            GitError::Patch(_) => ErrorKind::InvalidArgument,
        }
    }
}

/// Keep the context and resolution messages identical to Magit's.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PatchError {
    /// `git apply` expects context by default. A `-U0` diff has none.
    #[error("Not enough context to apply patch.  Increase the context")]
    NotEnoughContext,
    /// A combined diff (`diff --cc`) cannot be applied one hunk at a time.
    #[error("Cannot un-/stage resolution hunks.  Stage the whole file")]
    Combined,
    /// A partial diff cannot show every change the patch would touch.
    #[error("The diff was cut short")]
    Truncated,
    #[error("the diff has no file {0}")]
    NoFile(usize),
    #[error("file {file} of the diff has no hunk {hunk}")]
    NoHunk { file: usize, hunk: usize },
    #[error("the file has no {0} to apply")]
    NoPseudoHunk(&'static str),
    #[error("no hunk selected")]
    NothingSelected,
    #[error("the region selects no change")]
    NoChange,
    #[error(
        "the region selects no change on the {} side: its rows' changes show on the other side",
        if *new { "new" } else { "old" }
    )]
    NoChangeOnSide { new: bool },
    #[error("binary files can only be applied whole")]
    Binary,
    #[error("Change is already in the working tree")]
    AlreadyApplied,
    #[error("Unstaged changes in {0} overlap the staged change")]
    Overlap(RepoPath),
}
