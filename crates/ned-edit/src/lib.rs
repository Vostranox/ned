// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Editing commands, help pages and the settings menu. Commands run on the core thread.

pub mod buffer;
pub mod buffer_props;
pub mod case;
pub mod char_timer;
pub mod color_preview;
pub mod comment;
pub mod conflict;
pub mod count;
pub mod cursors;
pub mod delete;
pub mod eval;
pub mod file;
pub mod file_extra;
pub mod fold;
pub mod font_select;
pub mod format;
pub mod goto;
pub mod help;
pub mod hex;
pub mod image_mode;
pub mod indent;
pub mod insert;
pub mod isearch;
pub mod jump;
pub mod kbd_macro;
pub mod keymap_export;
pub mod kill;
pub mod labels;
pub mod language_install;
pub mod language_new;
pub mod lines;
pub mod mark;
pub mod markdown_preview;
pub mod modal;
pub mod motion;
pub mod numbers;
pub mod pairs;
pub mod paren;
pub mod pdf;
pub mod places;
pub mod quit;
pub mod rect;
pub mod repeat;
pub mod replace;
pub mod results;
pub mod scroll;
pub mod settings;
mod stale;
pub mod structure;
pub mod subword;
pub mod tabify;
pub mod textobj;
pub mod theme_select;
pub mod transpose;
pub mod undo;
pub mod undo_view;
pub mod vregex;
pub mod whitespace;
pub mod window;
mod word_classes;
mod words;

use std::rc::Rc;

use futures_util::future::LocalBoxFuture;
use ned_base::UnitId;
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};

type SyncHandler = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;
type AsyncHandler = fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>;
type EventHandler = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

type SyncCommand = (&'static str, &'static str, SyncHandler);

type AsyncCommand = (&'static str, &'static str, AsyncHandler);

fn install_per_selection_edits(
    reg: &mut Registrar<'_>,
    commands: &[SyncCommand],
) -> Result<(), RegisterError> {
    for &(name, doc, run) in commands {
        reg.command(motion::per_selection(
            CommandDef::anywhere(name, doc, Handler::Sync(run)).with_flags(CmdFlags::REQUIRES_WRITABLE),
        ))?;
    }
    Ok(())
}

fn global_subscription(unit: UnitId, kind: EventKind, once: bool, callback: EventHandler) -> Subscription {
    Subscription {
        id: Default::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once,
        is_async: false,
        callback: Callback::Rust(Rc::new(callback)),
        owner: unit,
    }
}

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    motion::install,
    insert::install,
    delete::install,
    mark::install,
    kill::install,
    undo::install,
    undo_view::install,
    cursors::install,
    rect::install,
    case::install,
    transpose::install,
    numbers::install,
    lines::install,
    modal::install,
    isearch::install,
    replace::install,
    results::install,
    vregex::install,
    color_preview::install,
    goto::install,
    labels::install,
    jump::install,
    window::install,
    buffer::install,
    buffer_props::install,
    file::install,
    file_extra::install,
    structure::install,
    textobj::install,
    indent::install,
    language_install::install,
    language_new::install,
    format::install,
    comment::install,
    image_mode::install,
    pdf::install,
    whitespace::install,
    tabify::install,
    count::install,
    paren::install,
    kbd_macro::install,
    repeat::install,
    quit::install,
    scroll::install,
    eval::install,
    settings::install,
    help::install,
    help::pages::install,
    help::describe::install,
    help::rows::install,
    help::apropos::install,
    help::guide::install,
    help::lua_ls::install,
    keymap_export::install,
    help::examples::install,
    help::search::install,
    subword::install,
    pairs::install,
    char_timer::install,
    theme_select::install,
    font_select::install,
    hex::install,
    markdown_preview::install,
    fold::install,
    conflict::install,
    places::install,
];

/// Roll back the registrar's unit to undo earlier hooks if a later hook fails.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}

/// Give the core loop a chance to handle other work between batches.
#[derive(Default)]
pub(crate) struct YieldOnce(bool);

impl std::future::Future for YieldOnce {
    type Output = ();

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        if self.0 {
            return std::task::Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}
