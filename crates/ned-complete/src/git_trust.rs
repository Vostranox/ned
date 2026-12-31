// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use project trust for programs named only by repository-local Git settings.
//! Trust follows the worktree and settings or `project.trusted_dirs`. Never prompt during a read.

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{BoxFuture, LocalBoxFuture};
use ned_base::CancelToken;
use ned_core::project::root::dir_name;
use ned_core::project::trust::{
    Decisions, GitOptions, Pending, Repositories, RepositoryPrograms, TrustState, repository_part,
};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_git::cli::Invocation;
use ned_git::repo::class::Classes;
use ned_git::{GitService, ProgramTrust, Programs};

use crate::pickers::files::{git_error, git_service};

pub fn decisions(cx: &mut Cx<'_>) -> Arc<dyn ProgramTrust> {
    Arc::new(Asked {
        decisions: Decisions::of(cx),
        core: cx.services().core.clone(),
    })
}

struct Asked {
    decisions: Decisions,
    core: CoreSender,
}

impl ProgramTrust for Asked {
    fn trusted(&self, worktree: PathBuf, programs: Arc<Programs>) -> BoxFuture<'static, bool> {
        let (decisions, core) = (self.decisions.clone(), self.core.clone());
        Box::pin(async move {
            let part = repository_part(programs.listing(), programs.keys());
            let state = decisions.state(&worktree, &part).await;
            if state == TrustState::Untrusted {
                core.apply("git.trust", move |cx| {
                    announce(cx.editor(), worktree, part.sha256, &programs.names());
                });
            }
            state == TrustState::Trusted
        })
    }
}

/// The repositories already announced, with the digest of what was left out.
#[derive(Default)]
struct Announced(HashSet<(PathBuf, String)>);

fn announce(ed: &mut Editor, worktree: PathBuf, digest: String, names: &str) {
    let name = dir_name(&worktree);
    if ed.ext.get_or_default::<Announced>().0.insert((worktree, digest)) {
        let review = ned_core::keymap::describe::KeyNames::here(ed).key("project.review_trust");
        ed.messages.push(format!(
            "[ned] {name}: git runs without {names}, which only the repository itself names; {review}"
        ));
    }
}

struct GitPrograms;

impl RepositoryPrograms for GitPrograms {
    fn pending(&self, core: AsyncCx, dir: PathBuf) -> LocalBoxFuture<'static, Option<(PathBuf, Pending)>> {
        Box::pin(async move {
            let service = core.update(git_service).ok()?;
            let repo = service.open(&dir).await.ok()?;
            let programs = repo.programs().await.ok()?;
            (!programs.is_empty()).then(|| {
                let part = repository_part(programs.listing(), programs.keys());
                (repo.paths().worktree.clone(), part)
            })
        })
    }

    fn options(
        &self,
        core: AsyncCx,
        dir: PathBuf,
        stage: bool,
        cancel: CancelToken,
    ) -> LocalBoxFuture<'static, Result<GitOptions, CmdError>> {
        Box::pin(async move {
            let service = core.update(git_service)?;
            let repo = service.open_cancellable(&dir, &cancel).await.map_err(git_error)?;
            let command = if stage {
                Invocation::new(Classes::INDEX, ["add"])
            } else {
                Invocation::read(["show"])
            };
            let command = repo.prepare(&command, &cancel).await.map_err(git_error)?;
            Ok(GitOptions {
                args: command.global_options().to_vec(),
                env: command.variables().to_vec(),
            })
        })
    }

    fn decided(&self, cx: &mut Cx<'_>) {
        if let Some(service) = cx.editor().ext.get::<GitService>().cloned() {
            cx.services()
                .rt
                .spawn(async move { service.trust_changed().await });
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.editor().ext.insert(Repositories(Rc::new(GitPrograms)));
    Ok(())
}
