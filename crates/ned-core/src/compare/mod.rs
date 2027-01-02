// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A comparison joins a buffer (B) to a base (A). Each keeps its own edits and undo history.
//! The compare commands open read-only snapshots. Staging can open an editable index.

pub mod base;
mod commands;
pub mod look;
pub mod markers;
pub mod model;
pub mod session;
pub mod undo;
pub mod words;

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{KeymapId, LanguageId, UnitId};
use smallvec::SmallVec;

use self::commands::Copy;
use self::look::Faces;
pub use self::session::{Comparison, Layout, Request, bases_changed, end, of_buffer, of_view, start};
use crate::command::StaticPlace;
use crate::command::def::{CmdError, CmdFlags, CommandDef, Handler};
use crate::cx::Cx;
use crate::event::{EventKind, Scope, Subscription};
use crate::face::spec::{ColorRef, FaceSpec};
use crate::keymap::layer::{self, LayerDef, LayerWhen};
use crate::keymap::map::{self, Predicate};
use crate::keymap::resolve::KeyCtx;
use crate::modal::state::StateKind;
use crate::mode::{Detect, ModeDef, ModeKind};
use crate::option::OptType;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Handle, Value};

pub const MODE: &str = "comparison";

pub const MAP: &str = "comparison-in-normal";

pub const OLD_LINE_MAP: &str = "on-compare-old-line";

pub const NAMESPACE: &str = "compare";

pub const SIDE_BY_SIDE: &str = "side_by_side";

pub const INLINE: &str = "inline";

fn layouts() -> OptType {
    OptType::Enum(Arc::from([SIDE_BY_SIDE, INLINE].map(Arc::from)))
}

crate::declare_options! {
    /// The initial layout for comparing two buffers. `side_by_side` puts the old version on the left
    /// and scrolls the two windows together. `inline` shows the old lines above their replacements
    /// in the new buffer. Use `\<comparison>\[compare.layout_toggle]` to switch layouts.
    /// Git status and diff buffers use `git.side_by_side`.
    pub LAYOUT: Arc<str> = "compare.layout", default Arc::from(SIDE_BY_SIDE),
        scopes GLOBAL | MODE | PROJECT | BUFFER, type layouts(), example Arc::from(INLINE);
    /// Automatically compare tracked text files with `HEAD` inline, regardless of `compare.layout`.
    /// Use `compare.end` or `compare.with_head` to stop comparing the current buffer.
    /// Run `compare.with_head` again to resume.
    pub INLINE_HEAD: bool = "compare.inline_head", default false, scopes GLOBAL | PROJECT,
        example true, apply inline_head_changed;
}

fn inline_head_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let disabled: Vec<_> = session::all(ed)
        .iter()
        .filter(|c| c.auto && !crate::option::opt(ed, INLINE_HEAD, c.b, c.b_view))
        .map(|c| c.id)
        .collect();
    for id in disabled {
        end(cx, id, None);
    }
    commands::inline_head_shown(cx);
    Ok(Value::Nil)
}

type SyncRun = fn(
    &mut Cx<'_>,
    &crate::command::invocation::Invocation,
    &crate::command::args::Args,
) -> crate::command::def::CmdResult;

type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

type KeyWhen = fn(&KeyCtx<'_>) -> bool;

type AsyncRun = fn(
    crate::cx::AsyncCx,
    crate::command::invocation::Invocation,
    crate::command::args::Args,
) -> futures_util::future::LocalBoxFuture<'static, crate::command::def::CmdResult>;

const ASYNC: [(&str, &str, AsyncRun); 5] = [
    (
        "compare.with_head",
        "Compare the buffer, including unsaved edits, with its file at Git's `HEAD`. Use `compare.layout` \
         unless `compare.inline_head` is on, which always starts inline. If the buffer already has a \
         comparison, end it.",
        commands::with_head,
    ),
    (
        "compare.with_index",
        "Compare the buffer with a read-only copy of its staged text in Git's index. This replaces an \
         automatic comparison with `HEAD`. If a manual comparison is open, end it. To stage edits from a \
         comparison, use `git.compare_stage`.",
        commands::with_index,
    ),
    (
        "compare.with_revision",
        "Compare the buffer with its file at a git revision read in the echo area (`HEAD` by default).",
        commands::with_revision,
    ),
    (
        "compare.files",
        "Compare the other window's file with the current one, or two files read in turn. The old file \
         defaults to the file of the most recently used other window visiting one, then to the current file; \
         the new one to the current file. It opens in the layout `compare.layout` sets. With two arguments, \
         give the old file first.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        commands::files,
    ),
    (
        "compare.buffers",
        "Compare the other window's buffer with the current one, or two buffers read in turn. The old \
         buffer defaults to the most recently used other window's buffer, then to the current buffer; the \
         new one to the current buffer. It opens in the layout `compare.layout` sets. With two arguments, \
         give the old buffer first.",
        commands::buffers,
    ),
];

const IN_COMPARISON: StaticPlace = StaticPlace::States(&[MODE, MAP]);

const STEPS: [(&str, &str, AsyncRun); 2] = [
    (
        "compare.undo",
        "In a comparison or a pane of a conflict's merge view (`conflict.merge_view`), undo the last \
         change made from this window. This includes edits here and hunks copied to the other side.",
        undo::undo,
    ),
    (
        "compare.redo",
        "In a comparison or a pane of a conflict's merge view (`conflict.merge_view`), redo the last \
         edit or hunk copy undone from this window with `compare.undo`.",
        undo::redo,
    ),
];

const IN_WINDOWS: [(&str, StaticPlace, &str, SyncRun); 8] = [
    (
        "compare.next_hunk",
        IN_COMPARISON,
        "In a compared window (`compare.with_head`, `compare.files`): move to the first line of the next hunk.\n\
         Use `\\<comparison>\\[compare.next_hunk]` in either window, or \
         `\\<comparison-in-normal>\\[compare.next_hunk]` in normal or special state.",
        |cx, inv, _| commands::hunk_motion(cx, inv.view, true),
    ),
    (
        "compare.previous_hunk",
        IN_COMPARISON,
        "In a compared window (`compare.with_head`, `compare.files`): move to the first line of the previous hunk.\n\
         Use `\\<comparison>\\[compare.previous_hunk]` in either window, or \
         `\\<comparison-in-normal>\\[compare.previous_hunk]` in normal or special state.",
        |cx, inv, _| commands::hunk_motion(cx, inv.view, false),
    ),
    (
        "compare.copy_hunk",
        IN_COMPARISON,
        "In a compared window (`compare.with_head`, `compare.files`): copy the hunk at point to the other \
         side, its lines replacing the other side's there (refused when that side is read-only).",
        |cx, inv, _| commands::copy_hunk(cx, inv.view, Copy::Over),
    ),
    (
        "compare.revert_hunk",
        IN_COMPARISON,
        "In a compared window (`compare.with_head`, `compare.files`): put the hunk at point back as the \
         other side has it (inline, as the base has it).",
        |cx, inv, _| commands::copy_hunk(cx, inv.view, Copy::Back),
    ),
    (
        "compare.visit_old_line",
        StaticPlace::States(&["on-compare-old-line"]),
        "On an old line woven inline (`compare.layout` inline): show the comparison side by side.\n\
         `\\<on-compare-old-line>\\[compare.visit_old_line]` selects the old side at the same line and column.",
        |cx, inv, _| commands::visit_old_line(cx, inv.view),
    ),
    (
        "compare.layout_toggle",
        IN_COMPARISON,
        "In a compared window (`compare.with_head`, `compare.files`): show the comparison the other way, \
         side by side or inline.",
        commands::layout_toggle,
    ),
    (
        "compare.swap",
        IN_COMPARISON,
        "In a compared window (`compare.files`, `compare.buffers`): swap the sides, the old one becoming \
         the new, each window keeping its buffer and point (refused against git, whose side is always the \
         old one).",
        commands::swap,
    ),
    (
        "compare.end",
        IN_COMPARISON,
        "In a compared window (`compare.with_head`, `compare.files`): quit the comparison.\n\
         After comparing two files or buffers it also restores the previous layout and focus.",
        commands::end,
    ),
];

/// The comparison's minor mode: no keys of its own (its layer has them, in its windows only).
fn mode() -> ModeDef {
    ModeDef {
        id: ned_base::ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Compare")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None::<LanguageId>,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "Compare shows differences between two buffers. In either compared window, \
             `\\<comparison>\\[compare.next_hunk]` and `\\[compare.previous_hunk]` move between hunks. \
             `\\[compare.copy_hunk]` copies a hunk across and `\\[compare.revert_hunk]` reverts it. \
             `compare.undo` takes back edits and copies made from this window. `\\[compare.layout_toggle]` switches \
             layouts, `\\[compare.swap]` swaps the sides and `\\[compare.end]` quits. Inline, old lines \
             are read-only and can be copied. `\\<on-compare-old-line>\\[compare.visit_old_line]` on an old \
             line opens it side by side.",
        ),
    }
}

/// Automatic comparisons leave the file's bindings alone until a difference appears.
fn in_compared_window(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    let Some(view) = ctx.view() else {
        return false;
    };
    let differs = |c: &Comparison| !c.auto || c.model.as_ref().is_some_and(|(m, _)| !m.hunks().is_empty());
    of_view(ed, view).is_some_and(|(c, _)| differs(c))
        && ctx
            .state()
            .and_then(|s| ed.reg.states.get(s))
            .is_some_and(|s| s.kind == StateKind::Command)
}

/// Old lines are read-only even in insert state.
fn on_old_line(ctx: &KeyCtx<'_>) -> bool {
    let ed = ctx.editor();
    ctx.view()
        .is_some_and(|view| look::weaves(ed, view) && crate::view::rows::head_as_kept(ed, view).is_some())
}

pub fn install_keys(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let maps: [(&str, &str, KeyWhen); 2] = [
        (
            MAP,
            "A comparison's keys over the modal state's, in its windows only (`compare.with_head`).",
            in_compared_window,
        ),
        (
            OLD_LINE_MAP,
            "A comparison's keys with the cursor on an old line woven inline, in every state.",
            on_old_line,
        ),
    ];
    for (name, doc, when) in maps {
        let keymap = map::define(reg, name, Some(Arc::from(doc)), None)?;
        layer::register(
            reg,
            LayerDef {
                name: Arc::from(name),
                // At equal priority the earlier state layer would win.
                priority: layer::priority::STATE + 1,
                keymap,
                when: LayerWhen::When(Predicate::Key(when)),
                owner: Default::default(),
                registered: 0,
            },
        )?;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
    let line = |role| FaceSpec {
        bg: palette(role),
        extend: Some(true),
        ..FaceSpec::default()
    };
    // Translucent word tints strengthen the line tint in both light and dark themes.
    let word = |r, g, b| FaceSpec {
        bg: Some(ColorRef::Rgba(ned_text::Rgba { r, g, b, a: 0x40 })),
        ..FaceSpec::default()
    };
    let faces = Faces {
        added: reg.face("compare-added", line("bg-green")),
        removed: reg.face("compare-removed", line("bg-red")),
        filler: reg.face(
            "compare-filler",
            FaceSpec {
                fg: palette("bg-highlight"),
                hatch: Some(true),
                ..FaceSpec::default()
            },
        ),
        added_word: reg.face("compare-word-added", word(0x40, 0xc0, 0x40)),
        removed_word: reg.face("compare-word-removed", word(0xd0, 0x40, 0x40)),
    };
    reg.extension(faces);
    crate::view::rows::own(
        reg.editor(),
        crate::view::rows::Owner {
            shows: look::weaves,
            cover: look::cover,
        },
    );
    crate::decor::namespace(reg.editor(), NAMESPACE);
    reg.mode(mode())?;
    for (name, doc, run) in ASYNC {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(run)))?;
    }
    // An undo command, so that the undos after it continue its chain.
    for (name, doc, run) in STEPS {
        reg.command(
            CommandDef::at(
                StaticPlace::States(&[MODE, MAP, "merge-view-versions-in-normal"]),
                name,
                doc,
                Handler::Async(run),
            )
            .with_flags(CmdFlags::UNDO),
        )?;
    }
    for (name, place, doc, run) in IN_WINDOWS {
        reg.command(CommandDef::at(place, name, doc, Handler::Sync(run)))?;
    }
    // Redisplay queues range events after event processing. A global listener would cost
    // unrelated buffers another turn of the core loop.
    let compared = || Scope::ModeNamed(Arc::from(MODE));
    let visited = EventKind::Feature(Arc::from(crate::files::visit::VISITED));
    let renamed = EventKind::Feature(Arc::from(crate::files::visit::RENAMED));
    let hooks: [(EventKind, Scope, Hook); 10] = [
        (EventKind::BufferChanged, Scope::Global, on_changed),
        (EventKind::BufferKilled, Scope::Global, on_killed),
        (EventKind::BufferSaved, Scope::Global, on_binding),
        (renamed, Scope::Global, on_binding),
        // Reverting reactivates the major mode and drops all minor modes.
        (EventKind::BufferModeChanged, Scope::Global, on_mode_changed),
        (EventKind::LayoutChanged, Scope::Global, on_layout),
        // A command may have shown another buffer in a compared window.
        (EventKind::CommandPost, Scope::Global, on_layout),
        (EventKind::ViewVisibleRange, compared(), on_shown),
        (EventKind::FocusChanged, Scope::Global, on_focus),
        (visited, Scope::Global, on_visited),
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
    Ok(())
}

fn buffer_of(args: &[Value]) -> Option<ned_base::BufferId> {
    match args.first() {
        Some(Value::Handle(Handle::Buffer(b))) => Some(*b),
        _ => None,
    }
}

fn on_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = buffer_of(args) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let ids = session::following(ed, b);
    for id in ids {
        session::schedule(cx, id);
    }
    Ok(Value::Nil)
}

fn on_killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = buffer_of(args) {
        commands::forget(cx.editor(), b);
        for id in session::following(cx.editor(), b) {
            end(
                cx,
                id,
                Some("A side of the comparison was killed: the comparison ended"),
            );
        }
    }
    Ok(Value::Nil)
}

/// A rename or Save As can leave the same window and buffer visiting another file.
fn on_binding(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(b) = buffer_of(args)
        && let Some((c, _)) = of_buffer(ed, b)
        && !c.still_bound(ed)
    {
        let id = c.id;
        end(cx, id, None);
    }
    Ok(Value::Nil)
}

fn on_mode_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = buffer_of(args) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let dropped = crate::mode::named(ed, MODE).is_some_and(|mode| {
        ed.buffers
            .get(b)
            .is_some_and(|buffer| !buffer.minors.contains(&mode))
    });
    if dropped && session::of_buffer(ed, b).is_some() {
        session::minor(cx, b, true);
    }
    Ok(Value::Nil)
}

fn on_layout(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let gone: Vec<(u64, bool)> = session::all(ed)
        .iter()
        .filter(|c| !session::still_shown(ed, c))
        .map(|c| (c.id, c.auto))
        .collect();
    for (id, auto) in gone {
        let note = (!auto).then_some("A side of the comparison left its window: the comparison ended");
        end(cx, id, note);
    }
    commands::inline_head_shown(cx);
    Ok(Value::Nil)
}

fn on_shown(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::View(view))) = args.get(1) {
        commands::shown(cx, *view);
    }
    Ok(Value::Nil)
}

/// Focus changed. Git may have moved the bases meanwhile.
fn on_focus(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    bases_changed(cx, |_, _, base| !matches!(base, base::Base::Buffer(_)));
    Ok(Value::Nil)
}

fn on_visited(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = buffer_of(args) {
        commands::inline_head_visited(cx, b);
    }
    Ok(Value::Nil)
}

#[cfg(test)]
mod tests;
