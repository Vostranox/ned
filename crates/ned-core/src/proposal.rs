// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `Review` falls back to `Prompt` without a sink or a reviewable form of the method.

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CallerId};
use ned_text::{ChangeSet, Text};

use crate::command::CmdError;
use crate::cx::AsyncCx;
use crate::registry::{RegisterError, Registrar};

/// Whole-buffer whitespace cleanup would also apply changes the reviewer left out.
pub struct ReviewSave(pub std::rc::Weak<()>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposalTarget {
    /// An open buffer, edited without saving.
    Buffer {
        id: BufferId,
        /// A request by path requires the buffer to keep visiting that path.
        path: Option<PathBuf>,
    },
    Path(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposalChange {
    Edits(ChangeSet),
    Text(Text),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub caller: CallerId,
    pub target: ProposalTarget,
    pub change: ProposalChange,
    pub reason: Arc<str>,
    /// When false, the caller writes the accepted text itself after review.
    pub writes: bool,
    /// Withhold review text when the agent may propose a change but may not read the file.
    pub withheld: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposalOutcome {
    Accepted,
    Rejected,
    Edited(Text),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalResult {
    pub outcome: ProposalOutcome,
    /// Encoded bytes written, zero for an unchanged file. A buffer-only edit has no count.
    pub bytes: Option<usize>,
}

/// Called from a core task without an editor borrow.
pub trait ProposalSink {
    /// An error means the review could not run. Rejection is a verdict.
    fn propose(
        &self,
        core: AsyncCx,
        p: Proposal,
    ) -> LocalBoxFuture<'static, Result<ProposalResult, CmdError>>;
}

pub async fn propose(core: &AsyncCx, p: Proposal) -> Result<ProposalResult, CmdError> {
    let sink = core.read(|r| r.editor().reg.hooks.proposal_sink.clone())?;
    let sink = sink.ok_or_else(|| CmdError::user("No review is installed for proposals"))?;
    sink.propose(core.clone(), p).await
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
