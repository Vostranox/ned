// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::BufferId;
use ned_core::command::Args;
use ned_core::mode::ModeDef;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::SectionWriter;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_git::{RepoHandle, RepoSnapshot, Scopes};

use crate::AsyncRun;
use crate::sections::{self, Change, GitView, mode_def};
use crate::status::{self, STATUS_MODE, Sections};

pub const STAGING_MODE: &str = "git-staging";

/// Staging inherits status commands without subscribing to all of status. Hidden views catch up on return.
pub struct StagingView(Sections);

impl StagingView {
    pub fn new(sections: Sections) -> StagingView {
        StagingView(sections)
    }
}

impl GitView for StagingView {
    fn mode(&self) -> &str {
        STAGING_MODE
    }

    fn side_by_side(&self) -> Option<bool> {
        Some(self.0.style().side_by_side)
    }

    fn with_layout(&self, on: bool) -> Option<Arc<dyn GitView>> {
        Some(Arc::new(Self(self.0.with_layout(on))))
    }

    fn scopes(&self) -> Scopes {
        Scopes::STAGING_BUFFER
    }

    fn build(
        &self,
        _repo: &RepoHandle,
        snapshot: &Arc<RepoSnapshot>,
        w: &mut SectionWriter,
    ) -> Result<(), CmdError> {
        let s = &self.0;
        s.error(w, snapshot);
        s.headers(w, snapshot);
        s.changes(w, snapshot, Change::Unstaged, true);
        s.changes(w, snapshot, Change::Staged, true);
        Ok(())
    }
}

/// `refresh` forces a rescan even when the snapshot is current.
pub fn open_staging(cx: &mut Cx<'_>, repo: &RepoHandle, refresh: bool) -> Result<BufferId, CmdError> {
    let view = Arc::new(StagingView::new(Sections::new(cx.editor(), repo)?));
    let name = format!("staging: {}", status::repo_name(repo));
    let b = sections::view_buffer(cx, repo, &name, view.clone())?;
    sections::show_with_heading(cx, b, |w| {
        let snapshot = repo.snapshot().for_display();
        w.data(snapshot.clone());
        view.0.headers(w, &snapshot);
    })?;
    if refresh {
        sections::rescan(repo, Scopes::STAGING_BUFFER);
    }
    Ok(b)
}

async fn staging(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = status::here(&core, &inv)
        .await?
        .ok_or_else(|| CmdError::user("Not inside a git repository"))?;
    core.update(|cx| open_staging(cx, &repo, false).map(drop))?
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let parent = ned_core::mode::named(reg.editor(), STATUS_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the status mode is not defined")))?;
    let owner = reg.unit();
    let doc = "The unstaged and staged changes of a git repository.";
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Staging")),
        ..mode_def(STAGING_MODE, parent, owner, doc)
    })?;
    let run: AsyncRun = |core, inv, args| Box::pin(staging(core, inv, args));
    reg.command(CommandDef::anywhere(
        "git.staging",
        "Show the staging buffer of the current repository, live: its unstaged and staged changes.\n\n\
         `g` (`git.refresh`) in it reads the repository again.",
        Handler::Async(run),
    ))?;
    Ok(())
}
