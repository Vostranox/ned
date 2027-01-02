// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use ned_core::command::StaticPlace;
use ned_core::keymap::resolve::KeyCtx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CommandDef, Handler};

use crate::AsyncRun;

mod args;
mod branches;
mod remotes;
mod stash;
#[cfg(test)]
mod tests;

pub(crate) use self::args::active_region;
pub(crate) use self::args::read_path;
pub(crate) use self::args::region_lines;
pub(crate) use self::args::without;
pub(crate) use self::args::{arg_value, directory_args, git_path, read_directory_in};
pub(crate) use self::args::{region_commits, region_newest_first};
pub(crate) use self::branches::{after_pick_abort, creation_log};
use self::branches::{branch_orphan, branch_shelve, branch_unshelve, checkout_remote_ref};
pub(crate) use self::remotes::read_remote;
use self::remotes::{remote_unshallow, update_default_branch};
use self::stash::stash_push;
pub(crate) use self::stash::stash_push_op;

pub(crate) type CommandRow = (&'static str, &'static str, AsyncRun);

pub(crate) fn register(reg: &mut Registrar<'_>, commands: &[CommandRow]) -> Result<(), RegisterError> {
    register_in(reg, StaticPlace::Anywhere, commands)
}

pub(crate) fn register_in(
    reg: &mut Registrar<'_>,
    place: StaticPlace,
    commands: &[CommandRow],
) -> Result<(), RegisterError> {
    for &(name, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

pub(crate) type KeyCondition = fn(&KeyCtx<'_>) -> bool;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.branch_orphan",
                "Create and check out an orphan branch from a start point. The revision defaults to the ref or \
             commit at point.",
                |c, i, a| Box::pin(branch_orphan(c, i, a)),
            ),
            (
                "git.checkout_remote_ref",
                "Fetch one of a remote's refs and check it out as FETCH_HEAD. The remote and ref prompts default \
             to the remote or ref at point.",
                |c, i, a| Box::pin(checkout_remote_ref(c, i, a)),
            ),
            (
                "git.branch_shelve",
                "Shelve a branch: move it to refs/shelved/DATE-BRANCH with its reflog. The branch defaults to the \
             branch at point.",
                |c, i, a| Box::pin(branch_shelve(c, i, a)),
            ),
            (
                "git.branch_unshelve",
                "Unshelve a branch: move it from refs/shelved/ back to refs/heads/.",
                |c, i, a| Box::pin(branch_unshelve(c, i, a)),
            ),
            (
                "git.update_default_branch",
                "Fetch the primary remote and update the local branch and its upstreams after a default branch \
                 rename. The old branch prompt defaults to the branch at point.",
                |c, i, a| Box::pin(update_default_branch(c, i, a)),
            ),
            (
                "git.remote_unshallow",
                "Fetch the missing history of this shallow clone with `git fetch --unshallow`.\n\n\
                 ned uses the configured fetch remote or asks you to choose one. If the clone tracks a single branch, \
                 ned may also offer to fetch all branches.",
                |c, i, a| Box::pin(remote_unshallow(c, i, a)),
            ),
            (
                "git.stash_push",
                "Run git stash push from the stash push menu, or open the menu from elsewhere. The file \
                 prompt defaults to the file at point.",
                |c, i, a| Box::pin(stash_push(c, i, a)),
            ),
        ],
    )
}
