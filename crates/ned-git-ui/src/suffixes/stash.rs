// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::command::Args;
use ned_core::{AsyncCx, CmdResult, Invocation};
use ned_git::WriteOp;
use ned_git::parse::quoted_path::RepoPath;

use crate::menus::{self, args_of, repository};
use crate::process_buffer::{self, GitRun};

const STASH_PUSH_MENU: &str = "git.stash_push";

/// The menu supplies switches, then the labels of the selected files after `--`.
pub(crate) fn stash_push_op(args: &[String]) -> WriteOp {
    let Some(split) = args.iter().position(|a| a == "--") else {
        return WriteOp::stash_push(args, None);
    };
    let paths: Vec<_> = args[split + 1..]
        .iter()
        .map(|s| RepoPath::from_label(s))
        .collect();
    WriteOp::stash_push(&args[..split], Some(&paths))
}

pub(super) async fn stash_push(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    if !menus::from_menu(&inv, STASH_PUSH_MENU) {
        return menus::open(&core, &inv, STASH_PUSH_MENU).await;
    }
    let repo = repository(&core, &inv).await?;
    let op = stash_push_op(&args_of(&core, &inv, STASH_PUSH_MENU)?);
    process_buffer::run(&core, &repo, GitRun::Write(op))
        .await
        .map(drop)
}
