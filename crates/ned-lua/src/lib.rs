// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The Lua VM and `ned.*` plugin API run on the core thread.

// Cargo unifies features, so a dependent can enable LuaJIT alongside the default Lua 5.4.
#[cfg(all(feature = "lua54", feature = "luajit"))]
compile_error!(
    "ned-lua: features `lua54` and `luajit` are both enabled; build with `--no-default-features` and \
     exactly one of them (never `--all-features`)"
);

pub mod api;
pub mod callable;
pub mod convert;
pub mod cx;
pub mod embed;
pub mod error;
pub mod interrupt;
pub mod module;
pub mod pkg;
pub mod plugin;
pub mod require;
pub mod sampler;
pub mod sandbox;
pub mod stubs;
pub mod task;
pub mod unit;
pub mod vm;

pub use callable::LuaFn;
pub use interrupt::LuaGuard;
pub use mlua;
pub use module::LuaModule;
pub use unit::{Registered, UnitOptions, UnitOutcome, UnitReport};
pub use vm::Vm;

use ned_core::registry::{RegisterError, Registrar};

type InstallHook = fn(&mut Registrar<'_>) -> Result<(), RegisterError>;

/// Install the VM first so later hooks can register their namespaces.
const INSTALL_HOOKS: &[InstallHook] = &[
    vm::install,
    interrupt::install,
    cx::install,
    convert::install,
    callable::install,
    task::install,
    unit::install,
    require::install,
    module::install,
    error::install,
    sandbox::install,
    sampler::install,
    stubs::install,
    embed::install,
    pkg::install,
    pkg::spec::install,
    pkg::lock::install,
    pkg::install::install,
    plugin::install,
    api::install,
    api::buffer::install,
    api::anchor::install,
    api::decor::install,
    api::command::install,
    api::kill::install,
    api::clipboard::install,
    api::jump::install,
    api::kbd_macro::install,
    api::keymap::install,
    api::modal::install,
    api::mode::install,
    api::filetype::install,
    api::on::install,
    api::option::install,
    api::face::install,
    api::theme::install,
    api::modeline::install,
    api::view::install,
    api::window::install,
    api::side::install,
    api::frame::install,
    api::tab::install,
    api::prompt::install,
    api::message::install,
    api::notify::install,
    api::popup::install,
    api::list::install,
    api::section::install,
    api::menu::install,
    api::locus::install,
    api::spawn::install,
    api::timer::install,
    api::fs::install,
    api::project::install,
    api::env::install,
    api::history::install,
    api::store::install,
    api::ui::install,
    api::input::install,
    api::perf::install,
    api::lua::install,
    api::help::install,
    api::language::install,
    api::syntax::install,
    api::session::install,
    api::test::install,
    api::test::core::install,
    api::test::proc::install,
    api::test::git::install,
    api::test::api::install,
    api::test::term::install,
    api::test::lsp::install,
    api::advice::install,
    api::cmd::install,
    api::space::install,
];

/// Rolling back the registrar's unit undoes the hooks that ran.
pub fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    INSTALL_HOOKS.iter().try_for_each(|hook| hook(reg))
}
