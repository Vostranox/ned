// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! In-place layout changes reuse the diff model. Comparisons open real buffers and
//! resolve entries again even on a blob cache hit, since `git add` can move the index.

use std::rc::Rc;
use std::sync::Arc;

use ned_core::command::StaticPlace;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::keymap::map::Predicate;
use ned_core::keymap::resolve::KeyCtx;
use ned_core::mode::{ModeDef, ModeKind};
use ned_core::option::OptType;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use ned_core::{CmdError, CommandDef, Cx, Handler};

use crate::AsyncRun;
use crate::SyncRun;
use crate::menus;
use crate::sections;
use crate::split::FillerFace;

mod blob;
mod entry;
mod in_place;
mod index_side;
mod sides;

pub(crate) use self::blob::blob_of;
use self::blob::{
    blaming, blob, blob_next, blob_previous, blob_visit_file, not_blob, not_side_by_side_key,
    side_by_side_key,
};
use self::entry::{
    Show, compare_commit, compare_dwim, compare_range, compare_show, compare_stash, hunk_compare,
};
pub(crate) use self::in_place::line_span;
pub(crate) use self::in_place::settle_layout;
pub(crate) use self::in_place::{before_render, rendered};
use self::in_place::{on_git_event, on_windows_changed, other_side, relayout_all, toggle};
pub(crate) use self::sides::refresh_pairs;

pub const SIDE_BY_SIDE_MODE: &str = "git-side-by-side";

pub const TOGGLE: &str = "diff.side_by_side";

const COMPARE_MENU: &str = "git.compare";

const NAMESPACE: &str = "git-side-by-side";

const OTHER_SIDE: &str = "diff.other_side";

const AUTO: &str = "auto";

const ALWAYS: &str = "always";

const NEVER: &str = "never";

ned_core::declare_options! {
    /// When git buffers that show diffs (the status, diff, revision and staging buffers) draw their hunks
    /// side by side, the old lines beside the new ones as rows of real text: `auto` while the window is at
    /// least `git.side_by_side_min_width` columns wide, and unified when it is narrower, switching by itself
    /// as a split, `\[window.delete_others]`, a frame resize or the text scale take the window's width across
    /// that; `always`; or `never`. A buffer shown in several windows follows the selected one, else the
    /// widest. `\<git-page>\[diff.side_by_side]` switches layouts for this buffer. Press it again to
    /// follow the option. In automatic mode, crossing the minimum width also restores that behavior.
    pub SIDE_BY_SIDE: Arc<str> = "git.side_by_side", default Arc::from(AUTO), scopes GLOBAL,
        type OptType::Enum(Arc::from([Arc::from(AUTO), Arc::from(ALWAYS), Arc::from(NEVER)])),
        apply relayout_all;
    /// The narrowest window, in columns of text, in which `git.side_by_side = "auto"` draws a git
    /// buffer's hunks side by side: 170 by default, so each side gets 84 cells, a line number of 5 and 79
    /// of text (about the 80 columns code is written to), beside the divider; a full-width frame is
    /// wider, a window split beside another one narrower.
    pub SIDE_BY_SIDE_MIN_WIDTH: u32 = "git.side_by_side_min_width", default 170, scopes GLOBAL,
        type OptType::Int { min: 40, max: 10_000 }, apply relayout_all;
}

type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

type KeyTest = fn(&KeyCtx<'_>) -> bool;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let filler = reg.face(
        "git-diff-filler",
        FaceSpec {
            bg: Some(ColorRef::Palette(Arc::from("bg1"))),
            ..FaceSpec::default()
        },
    );
    reg.extension(FillerFace(filler));
    install_options(reg)?;
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    install_mode(reg)?;
    let predicates: [(&str, KeyTest); 6] = [
        ("git_not_blob", not_blob),
        ("git_blob", blob),
        ("git_committed_blob", blob::committed_blob),
        ("git_blaming", blaming),
        ("git_side_by_side", side_by_side_key),
        ("git_not_side_by_side", not_side_by_side_key),
    ];
    for (name, test) in predicates {
        ned_core::keymap::map::define_predicate(reg, name, Predicate::Key(test))?;
    }
    let git = || Scope::ModeNamed(Arc::from(sections::GIT_MODE));
    let compared = || Scope::ModeNamed(Arc::from(ned_core::compare::MODE));
    let hooks: [(EventKind, Scope, Hook); 8] = [
        (EventKind::BufferChanged, git(), on_git_event),
        (EventKind::BufferCreated, Scope::Global, on_git_base),
        (EventKind::BufferChanged, compared(), index_side::on_changed),
        (
            EventKind::BufferCreated,
            Scope::Global,
            index_side::on_copy_created,
        ),
        // A resize or a text scale change can alter the number of columns without changing the layout tree.
        (EventKind::ViewVisibleRange, git(), on_git_event),
        (EventKind::CommandPost, git(), on_git_event),
        (EventKind::LayoutChanged, Scope::Global, on_windows_changed),
        (EventKind::FocusChanged, Scope::Global, |cx, args| {
            refresh_pairs(cx, |_, _, _| true);
            on_windows_changed(cx, args)
        }),
    ];
    for (kind, scope, hook) in hooks {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(hook)),
            owner: reg.unit(),
        });
    }
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::BufferKilled,
        // Run after compare so its closing message cannot obscure where the draft went.
        priority: -1,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(index_side::on_killed)),
        owner: reg.unit(),
    });
    let sync: [(&str, StaticPlace, &str, SyncRun); 2] = [
        (
            TOGGLE,
            StaticPlace::Modes(&["git-page"]),
            "In a git buffer (`git.status_dwim`): switch between side-by-side and unified hunks.",
            toggle,
        ),
        (
            OTHER_SIDE,
            StaticPlace::Modes(&["git-side-by-side"]),
            "In a side-by-side diff (`diff.side_by_side`): go to the other side of the line, at the same \
             column.",
            other_side,
        ),
    ];
    for (name, place, doc, run) in sync {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    install_async(reg)
}

/// Comparison and merge buffers can open while a command is already running.
fn on_git_base(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(b) = args.first().and_then(Value::as_buffer)
        && ed
            .buffers
            .get(b)
            .is_some_and(|buffer| buffer.ext.get::<ned_core::files::marks::GitText>().is_some())
        && let Some(repo) = sections::repo_of(ed, b)
    {
        sections::bind_tool(ed, b, &repo.paths().worktree);
    }
    Ok(Value::Nil)
}

fn install_async(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, StaticPlace, &str, AsyncRun); 13] = [
        (
            "git.blob_previous",
            StaticPlace::Anywhere,
            "Visit the previous blob that changed the file.",
            |c, i, a| Box::pin(blob_previous(c, i, a)),
        ),
        (
            "git.blob_next",
            StaticPlace::Modes(&["git-old-version"]),
            "In a blob buffer (`\\[git.find_file]`): visit the next blob that changed the file, or the file itself.",
            |c, i, a| Box::pin(blob_next(c, i, a)),
        ),
        (
            "git.blob_visit_file",
            StaticPlace::Modes(&["git-old-version"]),
            "In a blob buffer (`git.find_file`): visit the work tree's file of the blob, at the same line.",
            |c, i, a| Box::pin(blob_visit_file(c, i, a)),
        ),
        (
            "git.hunk_compare",
            StaticPlace::Modes(&[crate::gutter_ui::GUTTER_MODE]),
            "With the git gutter enabled (`\\[git.gutter_toggle]`): compare the buffer with its file at HEAD at the hunk at point, in `compare.layout`'s layout (with the index when the file has staged changes); a staged hunk shows HEAD beside the index, read-only.",
            |c, i, a| Box::pin(hunk_compare(c, i, a)),
        ),
        (
            COMPARE_MENU,
            StaticPlace::Anywhere,
            "Show the compare menu: compare, stage and resolve a file.",
            |c, i, _| Box::pin(async move { menus::open(&c, &i, COMPARE_MENU).await }),
        ),
        (
            "git.compare_dwim",
            StaticPlace::Anywhere,
            "Compare, stage or resolve the file at point, as fits; a staged change shows read-only.",
            |c, i, a| Box::pin(compare_dwim(c, i, a)),
        ),
        (
            "git.compare_stage",
            StaticPlace::Anywhere,
            "Stage parts of a file: the index compared with the work tree, each edit of the index's side, a \
             copied hunk included, staged at once. The file prompt defaults to the file at point.",
            |c, i, _| Box::pin(compare_show(c, i, Show::Stage)),
        ),
        (
            "git.compare_unstaged",
            StaticPlace::Anywhere,
            "Compare a file's unstaged changes: the index beside the work tree. The file prompt defaults to the file at point.",
            |c, i, _| Box::pin(compare_show(c, i, Show::Unstaged)),
        ),
        (
            "git.compare_staged",
            StaticPlace::Anywhere,
            "Compare a file's staged changes: HEAD beside the index, read-only. The file prompt defaults to the file at point.",
            |c, i, _| Box::pin(compare_show(c, i, Show::Staged)),
        ),
        (
            "git.compare_worktree",
            StaticPlace::Anywhere,
            "Compare a file with its HEAD. The file prompt defaults to the file at point.",
            |c, i, _| Box::pin(compare_show(c, i, Show::Worktree)),
        ),
        (
            "git.compare_commit",
            StaticPlace::Anywhere,
            "Compare a file of a commit with its parent. The file and revision prompts default to the file, \
             ref or commit at point.",
            |c, i, a| Box::pin(compare_commit(c, i, a)),
        ),
        (
            "git.compare_range",
            StaticPlace::Anywhere,
            "Compare a file in two revisions, read as a range. The file and revision prompts default to the \
             file, ref or commit at point.",
            |c, i, a| Box::pin(compare_range(c, i, a)),
        ),
        (
            "git.compare_stash",
            StaticPlace::Anywhere,
            "Compare a file of a stash with the commit it was made on. The prompts default to the stash and \
             file at point.",
            |c, i, a| Box::pin(compare_stash(c, i, a)),
        ),
    ];
    for (name, place, doc, run) in commands {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    Ok(())
}

fn install_mode(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let ed = reg.editor();
    let plain = ned_core::mode::named(ed, "plain")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the plain mode is not defined")))?;
    let owner = reg.unit();
    let side_by_side = reg.mode(ModeDef {
        kind: ModeKind::Minor { global: false },
        parent: None,
        lighter: Some(Arc::from("SbS")),
        ..sections::mode_def(
            SIDE_BY_SIDE_MODE,
            plain,
            owner,
            "A git buffer whose hunks show side by side; its own keys stay, \\<git-side-by-side>\\[diff.other_side] goes to the other side.",
        )
    })?;
    // The edit keymap also binds `diff.other_side`.
    ned_core::list::editable::yields_to_edit(reg, side_by_side);
    Ok(())
}
