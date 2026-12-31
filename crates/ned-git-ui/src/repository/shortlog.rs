// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::command::Args;
use ned_core::command::StaticPlace;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdResult, Invocation};

use crate::menus::{self, args_of, read_git, read_literal, repository};
use crate::revision::read_rev;
use crate::sections;
use crate::suffixes::register;

pub(crate) const MENU: &str = "git.shortlog";

const BUFFER: &str = "*git-shortlog*";

/// Git groups nothing under an empty trailer name. Ask at run time even for a saved choice.
const TRAILER_GROUP: &str = "--group=trailer:";

async fn shortlog(core: &AsyncCx, inv: &Invocation, rev: &str) -> CmdResult {
    let repo = repository(core, inv).await?;
    let mut argv = vec!["shortlog".to_owned()];
    let args = args_of(core, inv, MENU)?;
    let (flags, files) = ned_core::menu::spec::split_files(&args);
    for arg in flags {
        if arg == TRAILER_GROUP {
            let name = read_literal(core, inv, "Group by trailer: ", None, None).await?;
            argv.push(format!("{TRAILER_GROUP}{}", name.trim()));
        } else {
            argv.push(arg.clone());
        }
    }
    argv.push(rev.to_owned());
    argv.push("--".to_owned());
    let mut argv: Vec<_> = argv.into_iter().map(std::ffi::OsString::from).collect();
    argv.extend(menus::file_operands(files));
    let out = read_git(&repo, &argv).await?;
    let dir = repo.paths().worktree.clone();
    core.update(|cx| sections::show_report(cx, BUFFER, &dir, &out, true))?
        .map(drop)
}

async fn shortlog_since(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let tag = read_git(&repo, &["describe", "--tags", "--abbrev=0"])
        .await
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let rev = read_rev(&core, &inv, &repo, "Shortlog since", tag.as_deref()).await?;
    shortlog(&core, &inv, &format!("{rev}..")).await
}

async fn shortlog_range(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let rev = read_rev(&core, &inv, &repo, "Shortlog for revision or range", None).await?;
    shortlog(&core, &inv, &rev).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[(
            MENU,
            "Show the shortlog menu: a history summary of git shortlog.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, MENU).await }),
        )],
    )?;
    crate::suffixes::register_in(
        reg,
        StaticPlace::States(&["menu:git.shortlog"]),
        &[
            (
                "git.shortlog_since",
                "In the shortlog menu (`git.shortlog`): summarize the commits since a revision. The revision \
             defaults to the ref or commit at point.",
                |c, i, a| Box::pin(shortlog_since(c, i, a)),
            ),
            (
                "git.shortlog_range",
                "In the shortlog menu (`git.shortlog`): summarize a revision or a range. The revision defaults to \
             the ref or commit at point.",
                |c, i, a| Box::pin(shortlog_range(c, i, a)),
            ),
        ],
    )
}
