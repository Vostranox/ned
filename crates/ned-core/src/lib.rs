// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The editor runs on the core thread only (`Editor: !Send`).
//! Modules register their definitions through `install` hooks.

pub mod api_registry;
pub mod buffer;
pub mod builtins;
pub mod clipboard;
pub mod command;
pub mod compare;
pub mod cx;
pub mod decor;
pub mod diagnostics;
pub mod edit;
pub mod edit_session;
pub mod editor;
pub mod event;
pub mod exec;
pub mod ext;
pub mod face;
pub mod files;
pub mod help;
pub mod help_look;
pub mod image;
pub mod jobs_ui;
pub mod keymap;
pub mod kill;
pub mod link;
pub mod list;
pub mod lua_syntax;
pub mod menu;
pub mod modal;
pub mod mode;
pub mod option;
pub mod payload;
pub mod project;
pub mod prompt;
pub mod proposal;
pub mod redisplay;
pub mod registry;
pub mod runtime;
pub mod section;
pub mod select;
pub mod server;
pub mod session;
pub mod shell;
pub mod space;
pub mod syntax;
pub mod term;
pub mod unit;
pub mod value;
pub mod view;

pub use crate::buffer::{Buffer, BufferKind};
pub use crate::command::{
    CmdError, CmdFlags, CmdOutcome, CmdResult, CommandDef, Handler, Invocation, Outcome,
};
pub use crate::cx::{AsyncCx, Cx, ReadCx, Reentrant, UndoStep};
pub use crate::editor::{Editor, RouteChange};
pub use crate::registry::{Feature, OwnerClass, RegisterError, Registrar};
pub use crate::runtime::{
    Apply, BatchApply, CoreLoop, CoreSender, GateState, InputGate, Progress, ScriptCall, Services,
    TaskHandle, TaskScope, Then,
};
pub use crate::value::{Callback, Handle, ScriptError, ScriptFn, SourceLoc, Value};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

const INSTALL_HOOKS: &[InstallHook] = &[
    editor::install,
    cx::install,
    value::install,
    builtins::install,
    ext::install,
    unit::install,
    payload::install,
    kill::install,
    clipboard::install,
    edit_session::install,
    jobs_ui::install,
    api_registry::install,
    term::install,
    shell::install,
    exec::install,
    help::install,
    help_look::install,
    proposal::install,
    runtime::install,
    runtime::core_loop::install,
    runtime::inbox::install,
    runtime::batch_apply::install,
    runtime::gate::install,
    runtime::task::install,
    runtime::timer::install,
    runtime::services::install,
    runtime::supervisor::install,
    runtime::defer::install,
    runtime::feed::install,
    runtime::waits::install,
    runtime::spawn::install,
    buffer::install,
    buffer::kind::install,
    buffer::name::install,
    buffer::lifecycle::install,
    buffer::provider::install,
    buffer::external::install,
    edit::install,
    edit::open_tx::install,
    edit::commit::install,
    edit::readonly::install,
    edit::merge::install,
    edit::prepared::install,
    select::install,
    select::ops::install,
    select::each::install,
    select::rect::install,
    select::goal::install,
    select::marks::install,
    view::install,
    view::view::install,
    view::window::install,
    view::frame::install,
    view::tab::install,
    view::float::install,
    view::display_rule::install,
    view::history::install,
    view::config::install,
    prompt::install,
    prompt::buffer::install,
    prompt::echo::install,
    prompt::messages::install,
    prompt::messages_look::install,
    prompt::notify::install,
    prompt::completer::install,
    command::install,
    command::def::install,
    command::args::install,
    command::dispatch::install,
    command::invocation::install,
    command::history::install,
    command::kbd_macro::install,
    command::lossage::install,
    keymap::install,
    keymap::map::install,
    keymap::layer::install,
    keymap::resolve::install,
    keymap::transient::install,
    keymap::prefix_arg::install,
    keymap::repeat::install,
    keymap::describe::install,
    keymap::source::install,
    keymap::conflicts::install,
    modal::install,
    modal::state::install,
    modal::initial::install,
    modal::session::install,
    mode::install,
    mode::def::install,
    mode::activate::install,
    mode::detect::install,
    event::install,
    event::kinds::install,
    event::bus::install,
    option::install,
    option::def::install,
    option::editing::install,
    option::scope::install,
    option::store::install,
    option::provenance::install,
    option::editorconfig::install,
    face::install,
    face::spec::install,
    face::realize::install,
    face::theme::install,
    decor::install,
    decor::producers::install,
    decor::viewport::install,
    image::install,
    image::inline::install,
    syntax::install,
    syntax::state::install,
    syntax::sched::install,
    syntax::barrier::install,
    syntax::decorator::install,
    list::install,
    list::index::install,
    list::grammar::install,
    list::locus::install,
    list::editable::install,
    list::provider::install,
    section::install,
    section::doc::install,
    section::build::install,
    section::apply::install,
    section::keyed::install,
    section::visibility::install,
    menu::install,
    menu::spec::install,
    menu::engine::install,
    menu::history::install,
    files::install,
    files::visit::install,
    files::context::install,
    files::save::install,
    files::sync::install,
    files::revert::install,
    files::conflict::install,
    files::attribution::install,
    files::encoding::install,
    diagnostics::install,
    diagnostics::store::install,
    diagnostics::map::install,
    project::install,
    project::root::install,
    project::config::install,
    project::trust::install,
    session::install,
    session::record::install,
    session::restore::install,
    session::recipe::install,
    server::install,
    redisplay::install,
    redisplay::sig::install,
    redisplay::view::install,
    redisplay::modeline::install,
    redisplay::echo::install,
    redisplay::floats::install,
    redisplay::frame_layout::install,
    redisplay::publish::install,
    redisplay::shot::install,
    redisplay::index::install,
    // Menus register after the mode line so their pointer sink runs first.
    menu::navigate::install,
    space::install,
    face::check::install,
    files::remote::install,
    files::wsl::install,
    project::remote::install,
    compare::install,
];

pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
