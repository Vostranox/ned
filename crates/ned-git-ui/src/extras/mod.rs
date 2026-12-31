// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::command::StaticPlace;
use ned_core::keymap::map::{Predicate, define_predicate};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CommandDef, Handler};

use crate::suffixes::register;

mod apply;
mod describe;
mod jump;
mod launch;
mod lock;
mod shortstat;

use self::apply::{apply, apply_3way};
pub(crate) use self::apply::{apply_args, diff_context};
use self::describe::describe_section;
pub(crate) use self::jump::section_headings;
use self::jump::{
    JUMP_PREDICATES, JUMPS, display_repository_buffer, jump_command, jump_to_section, status_jump,
};
pub(crate) use self::launch::{child_var, have_tool};
use self::launch::{gitk, mergetool, run_git_gui};
pub use self::lock::BufferLock;
pub use self::lock::locked_name;
use self::lock::toggle_buffer_lock;
pub use self::shortstat::Shortstat;
pub use self::shortstat::Shortstats;
use self::shortstat::margin_toggle_shortstat;
pub use self::shortstat::read_missing_shortstats;
pub use self::shortstat::shortstats_of;

pub const FILE_MAP: &str = "on-git-file";

const JUMP_MENU: &str = "git.status_jump";

/// The width of the shortstat margin's column (`%5s %5s%4s`).
pub(crate) const SHORTSTAT_WIDTH: usize = 15;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.keymap(FILE_MAP);
    for (name, holds) in JUMP_PREDICATES {
        define_predicate(reg, name, Predicate::Key(holds))?;
    }
    define_predicate(
        reg,
        "git_no_buffer_lock",
        Predicate::Key(|ctx| ctx.mode().is_none_or(|mode| !lock::lockable(ctx.editor(), mode))),
    )?;
    define_predicate(
        reg,
        "git_no_shortstat",
        Predicate::Key(|ctx| !shortstat::supports_shortstat(ctx.editor(), ctx.buffer())),
    )?;
    for jump in &JUMPS {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["git-status"]),
            jump.command,
            jump.doc,
            Handler::Sync(jump_command),
        ))?;
    }
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["git-page"]),
        "git.describe_section",
        "In a git buffer (`git.status_dwim`): show the type, value and range of the section at point.",
        Handler::Sync(describe_section),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["git-diff", "git-log", "git-revision", "git-stash"]),
        "git.toggle_buffer_lock",
        "Lock or unlock a diff, log, revision or stash buffer. While locked, opening another \
         value leaves this buffer in place.",
        Handler::Sync(toggle_buffer_lock),
    ))?;
    crate::suffixes::register_in(
        reg,
        StaticPlace::Modes(&["git-status"]),
        &[
            (
                "git.status_jump",
                "In the status buffer (`git.status_dwim`): show its jump menu: go to a section.",
                |c, i, a| Box::pin(status_jump(c, i, a)),
            ),
            (
                "git.jump_to_section",
                "In the status buffer (`git.status_dwim`): jump to one of its sections, picked by its \
                 heading.",
                |c, i, a| Box::pin(jump_to_section(c, i, a)),
            ),
        ],
    )?;
    register(
        reg,
        &[(
            "git.display_repository_buffer",
            "Show another git buffer of this repository.\n\nOn empty input, \\<picker>\\[prompt.submit_input] selects its most recently visited other buffer.",
            |c, i, a| Box::pin(display_repository_buffer(c, i, a)),
        )],
    )?;
    crate::suffixes::register_in(
        reg,
        StaticPlace::Modes(&["git-log"]),
        &[(
            "git.margin_toggle_shortstat",
            "In a log buffer (`git.log_menu`): switch its margin between the author and date and each \
                 commit's shortstat counts.",
            |c, i, a| Box::pin(margin_toggle_shortstat(c, i, a)),
        )],
    )?;
    crate::suffixes::register_in(
        reg,
        StaticPlace::Modes(&["git-page"]),
        &[
            (
                "git.apply",
                "On a file or hunk in a git buffer (`git.status_dwim`): apply the change at point (a file, \
                 a hunk or the region's lines) to the work tree.",
                |c, i, a| Box::pin(apply(c, i, a)),
            ),
            (
                "git.apply_3way",
                "On a file or hunk in a git buffer (`git.status_dwim`): apply the change at point to the \
                 work tree, falling back to a 3-way merge, which applies it to the index too.",
                |c, i, a| Box::pin(apply_3way(c, i, a)),
            ),
        ],
    )?;
    register(
        reg,
        &[
            (
                "git.run_gitk",
                "Run gitk in the repository's top level.",
                |c, i, _| Box::pin(async move { gitk(&c, &i, &[]).await }),
            ),
            (
                "git.run_gitk_all",
                "Run gitk --all in the repository's top level.",
                |c, i, _| Box::pin(async move { gitk(&c, &i, &["--all"]).await }),
            ),
            (
                "git.run_gitk_branches",
                "Run gitk --branches in the repository's top level.",
                |c, i, _| Box::pin(async move { gitk(&c, &i, &["--branches"]).await }),
            ),
            (
                "git.run_git_gui",
                "Run git gui in the repository's top level.",
                |c, i, a| Box::pin(run_git_gui(c, i, a)),
            ),
            (
                "git.mergetool",
                "Resolve an unmerged file with git mergetool --gui; `Mergetool settings` in the compare \
             menu (`\\<git-page>\\[git.compare]` in a git buffer) sets the mergetool up. The file defaults to the file at point.",
                |c, i, a| Box::pin(mergetool(c, i, a)),
            ),
        ],
    )
}
