// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `editor.wait` holds `ned-edit` and `ned --wait` open until the edit session ends.

use std::path::{Path, PathBuf};

use futures_util::future::BoxFuture;
use ned_api_proto::methods::{
    EditorWait, EditorWaitParams, EditorWaitResult, Method, absolute_named_path, absolute_path,
};
use ned_core::edit_session::{self, EditEnd, Placement};
use ned_core::registry::{RegisterError, Registrar};
use ned_platform::path::shown;
use ned_rpc::RpcError;

use super::reach::{self, Named};
use super::{Exec, MethodCx, checked, failure, prompting};
use crate::server::policy::CallerClass;
use crate::server::question::Subject;

/// Resolve against the caller's directory without touching the disk.
pub(crate) fn absolute(path: &str, cwd: Option<&str>) -> Result<PathBuf, RpcError> {
    absolute_with(path, cwd, absolute_path)
}

pub(super) fn absolute_visit(
    path: &str,
    cwd: Option<&str>,
    path_location: Option<bool>,
) -> Result<PathBuf, RpcError> {
    absolute_with(
        path,
        cwd,
        if path_location == Some(true) {
            absolute_named_path
        } else {
            absolute_path
        },
    )
}

fn absolute_with(
    path: &str,
    cwd: Option<&str>,
    resolve: fn(&Path, &Path) -> PathBuf,
) -> Result<PathBuf, RpcError> {
    let path = Path::new(path);
    let dir = match cwd
        .map(Path::new)
        .filter(|dir| ned_platform::fs::ssh::is_absolute(dir))
    {
        Some(dir) => dir,
        None if ned_platform::fs::ssh::is_absolute(path) => Path::new("/"),
        None => {
            return Err(RpcError::invalid_params(format!(
                "{} is relative: give an absolute path",
                path.display()
            )));
        }
    };
    Ok(resolve(path, dir))
}

/// Agent sessions must leave focus in the user's window.
fn placement(class: CallerClass) -> Placement {
    match class {
        CallerClass::Agent => Placement::Aside,
        CallerClass::User => Placement::Opened,
        CallerClass::Job => Placement::Selected,
    }
}

fn check(cx: MethodCx, params: &mut EditorWaitParams) -> BoxFuture<'_, Result<Option<Subject>, RpcError>> {
    Box::pin(async move {
        let path = absolute_visit(&params.path, params.cwd.as_deref(), params.path_location)?;
        params.path = shown(&path).into_owned();
        let located = params.path_location == Some(true);
        reach::vet(&cx, EditorWait::NAME, &mut params.path, Named::Edited { located }).await
    })
}

fn wait(cx: MethodCx, params: EditorWaitParams) -> BoxFuture<'static, Result<EditorWaitResult, RpcError>> {
    Box::pin(async move {
        let path = absolute_visit(&params.path, params.cwd.as_deref(), params.path_location)?;
        let caller = cx.caller.id;
        let placement = placement(cx.caller.class);
        let cancel = cx.cancel.clone();
        // Let the visit and session clean up through the token after the caller leaves.
        let end = prompting(&cx.core, caller, move |core| {
            Box::pin(async move {
                let (file, at) = ned_core::files::location::VisitPosition::resolve(
                    &core,
                    &path,
                    params.line,
                    params.col,
                    params.path_location,
                    &cancel,
                )
                .await?;
                let commit = params.git_commit.map(|git| edit_session::GitCommit {
                    head: git.head,
                    tree: git.tree,
                    amend: git.amend,
                });
                let target = edit_session::EditTarget {
                    path: file.to_path_buf(),
                    commit,
                };
                edit_session::wait_at(&core, target, caller, at, placement, &cancel).await
            })
        })
        .await?
        .map_err(|e| failure(&e))?;
        let status = match end {
            EditEnd::Finished => "done",
            EditEnd::Cancelled => "cancelled",
        };
        Ok(EditorWaitResult {
            status: status.to_owned(),
        })
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.api_method(checked::<EditorWait>(Exec::Task, false, wait, check));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_made_absolute_and_clean() {
        // Windows needs a drive for an absolute path, even with `/` separators.
        let root = if ned_platform::RUNNING_ON_WINDOWS {
            "C:"
        } else {
            ""
        };
        assert_eq!(
            absolute(&format!("{root}/a/./b/../c"), None).unwrap(),
            PathBuf::from(format!("{root}/a/c"))
        );
        assert_eq!(
            absolute(".git/COMMIT_EDITMSG", Some(&format!("{root}/repo"))).unwrap(),
            PathBuf::from(format!("{root}/repo/.git/COMMIT_EDITMSG"))
        );
        assert!(absolute("x", None).is_err());
        assert!(absolute("x", Some("relative")).is_err());
    }
}
