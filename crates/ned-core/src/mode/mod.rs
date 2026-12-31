// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mode activation runs in `update`. Deferred script hooks resume the chain in their continuations.

pub mod activate;
pub mod def;
pub mod detect;

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{ErrorKind, KeymapId, Kinded, ModeId, UnitId};
use smallvec::SmallVec;

pub use self::def::{Detect, ModeDef, ModeKind, ModePredicate};
use crate::buffer::BufferFlags;
use crate::buffer::lifecycle::PLAIN;
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::keymap::layer;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Handle, Value};

pub const HELP_PAGE: &str = "help-page";

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModeError {
    #[error("no such buffer")]
    NoBuffer,
    #[error("unknown mode `{0}`")]
    UnknownMode(Arc<str>),
    #[error("`{0}` is not a major mode")]
    NotMajor(Arc<str>),
    #[error("`{0}` is not a buffer-local minor mode")]
    NotLocalMinor(Arc<str>),
    #[error("`{0}` is not a global minor mode")]
    NotGlobalMinor(Arc<str>),
}

impl Kinded for ModeError {
    fn kind(&self) -> ErrorKind {
        match self {
            ModeError::NoBuffer | ModeError::UnknownMode(_) => ErrorKind::NotFound,
            ModeError::NotMajor(_) | ModeError::NotLocalMinor(_) | ModeError::NotGlobalMinor(_) => {
                ErrorKind::InvalidArgument
            }
        }
    }
}

impl From<ModeError> for CmdError {
    fn from(err: ModeError) -> Self {
        CmdError::failed(err.kind(), &err)
    }
}

pub fn named(ed: &crate::editor::Editor, name: &str) -> Option<ModeId> {
    ed.reg.modes.id(name)
}

/// Exclude feature-owned `page` buffers and the internal root `plain`.
pub fn is_editing_major(ed: &crate::editor::Editor, mode: ModeId) -> bool {
    let modes = &ed.reg.modes;
    let page = named(ed, "page");
    mode != PLAIN
        && modes.get(mode).is_some_and(ModeDef::is_major)
        && page.is_none_or(|page| !def::derived_p(modes, mode, page))
}

pub fn editing_majors(ed: &crate::editor::Editor) -> Vec<Arc<str>> {
    let mut names: Vec<Arc<str>> = ed
        .reg
        .modes
        .iter()
        .filter(|(id, def)| named(ed, &def.name) == Some(*id) && is_editing_major(ed, *id))
        .map(|(_, def)| Arc::clone(&def.name))
        .collect();
    names.sort();
    names
}

pub(crate) fn builtin(name: &str, parent: ModeId, doc: &str) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(name),
        kind: ModeKind::Major,
        parent: Some(parent),
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(doc),
    }
}

fn read_only(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(buffer))) = args.first()
        && let Some(b) = cx.editor().buffers.get_mut(*buffer)
    {
        b.flags.insert(BufferFlags::READ_ONLY);
    }
    Ok(Value::Nil)
}

/// `runtime/lua/ned/keys/pages.lua` undefines `edit.self_insert` in `page` so the
/// initial-state guess selects the special state.
pub fn register_hierarchy(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let mut text = builtin("text", PLAIN, "Plain text: prose, notes, commit messages.");
    text.detect.files = vec![Arc::from("*.txt"), Arc::from("*.text")];
    let word_wrap = reg.editor().reg.options.id(crate::view::view::WORD_WRAP.name);
    if let Some(word_wrap) = word_wrap {
        text.options.push((word_wrap, Value::Bool(true)));
    }
    reg.mode(text)?;
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Prog")),
        ..builtin("code", PLAIN, "The parent of every programming language's mode.")
    })?;
    let page = reg.mode(ModeDef {
        lighter: Some(Arc::from("Special")),
        setup: Some(Callback::Rust(Rc::new(read_only))),
        ..builtin(
            "page",
            PLAIN,
            "Generated, read-only buffers whose letters are commands.",
        )
    })?;
    reg.mode(builtin(
        "list",
        page,
        "Buffers of items: directories, compilations, search results and the other lists.",
    ))?;
    let mut help = builtin(HELP_PAGE, page, "Help pages.");
    help.lighter = Some(Arc::from("Help"));
    // Manual pages often have lines wider than a side window.
    if let Some(word_wrap) = word_wrap {
        help.options.push((word_wrap, Value::Bool(true)));
    }
    reg.mode(help)?;
    // `messages.copy` must override normal-state bindings in modal schemes.
    let mode = reg.mode(ModeDef {
        lighter: Some(Arc::from("Messages")),
        ..builtin("message-log", page, "The message log.")
    })?;
    let keymap = reg.keymap("message-log-override");
    layer::register(
        reg,
        layer::LayerDef {
            name: Arc::from("message-log-override"),
            priority: layer::priority::STATE + 1,
            keymap,
            when: layer::LayerWhen::Mode(mode),
            owner: Default::default(),
            registered: 0,
        },
    )?;
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register_hierarchy(reg)
}
