// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use super::place::{CommandPlace, StaticPlace};
use futures_util::future::LocalBoxFuture;
use ned_base::trace::PanicReport;
use ned_base::{Cancelled, CommandId, ErrorKind, Kinded, ScriptRef, UnitId};

use super::args::{ArgSpec, Args};
use super::invocation::Invocation;
use super::lazy::LazyPackage;
use crate::cx::{AsyncCx, Cx, Reentrant};
use crate::registry::{RegisterError, Registrar};
use crate::select::each::SelCx;
use crate::value::{ScriptError, SourceLoc, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CommandKind {
    Once,
    /// For every selection, last to first, in one transaction.
    #[default]
    PerSelection,
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CmdFlags: u32 {
        const KEEP_SELECTION = 1;
        const KEEP_GOAL = 1 << 1;
        /// A text motion that supports Shift selection and can be listed in editing.select_on_move_commands.
        const SHIFT_SELECT = 1 << 2;
        /// Reject the command in a read-only buffer before the handler runs.
        const REQUIRES_WRITABLE = 1 << 3;
        /// Merge up to 20 more consecutive runs into the first undo node.
        const AMALGAMATE = 1 << 4;
        /// A kill: consecutive kills append.
        const KILL = 1 << 5;
        /// A yank: `edit.yank_pop` may follow.
        const YANK = 1 << 6;
        /// Keep the current undo chain open.
        const UNDO = 1 << 7;
        const NO_REPEAT = 1 << 8;
        /// Marks a command for exclusion from `command.execute` history.
        const NO_HISTORY = 1 << 9;
        /// Incompatible with multiple cursors.
        const MC_BLOCKED = 1 << 10;
        /// Agents may run it through ned-api without an approval prompt.
        const AGENT_SAFE = 1 << 11;
        /// Save the position before the jump.
        const PUSH_MARK = 1 << 12;
        /// Never holds the input gate.
        const BACKGROUND = 1 << 13;
        const PLACEHOLDER = 1 << 14;
        /// When invoked from a prompt that does not bind it, open the first prompt as its child.
        const LAUNCHER = 1 << 15;
        /// A horizontal motion that can consume a selection instead of taking a step.
        const HORIZONTAL = 1 << 16;
        /// A true argument changes how the command uses a selection, keeping its identity in key hints.
        const SELECTION_VARIANT = 1 << 17;
        /// From a prompt, act on its input even when invoked by name or repeated.
        const ACTS_ON_TEXT = 1 << 18;
        /// Prefer the key that passes `"lookup"` when naming the jump command in help and menus.
        const LOOKUP_VARIANT = 1 << 19;
        /// A function bound to a key. Its generated command name lasts only for this registration.
        const ANONYMOUS = 1 << 20;
        /// Reads or changes the rows of the current list.
        const LIST_ROWS = 1 << 21;
        /// Targets the buffer's directory, independent of the section being redrawn.
        const BUFFER_DIRECTORY = 1 << 22;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DelSel {
    Replace,
    Yank,
    /// The command supersedes the region: it is deleted and the command does nothing else.
    Supersede,
}

pub type CmdResult = Result<(), CmdError>;

pub type CmdOutcome = Result<Outcome, CmdError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    Done,
    Backgrounded,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum CmdError {
    /// One echo line, no bell.
    #[error("{0}")]
    User(Arc<str>),
    /// A user error whose text already includes formatted keys and literal user input.
    #[error("{0}")]
    UserLiteral(Arc<str>),
    /// The cause already showed this error. Only the caller needs the text.
    #[error("{0}")]
    Reported(Arc<str>),
    /// `Cancelled` in the echo area.
    #[error("Cancelled")]
    Quit,
    /// Nothing is shown.
    #[error("cancelled")]
    Cancelled,
    /// The user stopped a job the command ran: the job's last line, shown as it is.
    #[error("{0}")]
    Stopped(Arc<str>),
    /// A local read for which the editor can offer to retry as administrator.
    #[error("{message}")]
    ReadDenied {
        path: Arc<std::path::Path>,
        message: Arc<str>,
    },
    /// The echo omits the traceback recorded in `Messages`.
    #[error("{message}")]
    Failed {
        kind: ErrorKind,
        message: Arc<str>,
        traceback: Option<Arc<str>>,
    },
    #[error("re-entered the editor from {origin}")]
    Reentrant { origin: SourceLoc },
    /// A contained panic taints the editor.
    #[error("internal error: {0}")]
    Internal(PanicReport),
}

impl CmdError {
    pub fn user(message: impl Into<Arc<str>>) -> Self {
        CmdError::User(message.into())
    }

    pub fn failed(kind: ErrorKind, err: &dyn fmt::Display) -> Self {
        CmdError::Failed {
            kind,
            message: err.to_string().into(),
            traceback: None,
        }
    }

    pub fn into_script(self, interrupt_key: ned_display::Key) -> ScriptError {
        match self {
            CmdError::Reentrant { origin } => ScriptError::Reentrant { origin },
            CmdError::Quit => ScriptError::Interrupted(interrupt_key.to_string()),
            CmdError::Cancelled => ScriptError::Cancelled,
            err => ScriptError::Raised {
                kind: err.kind(),
                message: err.to_string().into(),
                traceback: None,
            },
        }
    }
}

impl Kinded for CmdError {
    fn kind(&self) -> ErrorKind {
        match self {
            CmdError::User(_) | CmdError::UserLiteral(_) | CmdError::Reported(_) => ErrorKind::User,
            CmdError::Quit => ErrorKind::Quit,
            CmdError::Cancelled | CmdError::Stopped(_) => ErrorKind::Cancelled,
            CmdError::ReadDenied { .. } => ErrorKind::PermissionDenied,
            CmdError::Failed { kind, .. } => *kind,
            CmdError::Reentrant { .. } => ErrorKind::Reentrant,
            CmdError::Internal(_) => ErrorKind::Internal,
        }
    }
}

impl From<Reentrant> for CmdError {
    fn from(e: Reentrant) -> Self {
        CmdError::Reentrant {
            origin: SourceLoc::of(e.at),
        }
    }
}

impl From<Cancelled> for CmdError {
    fn from(_: Cancelled) -> Self {
        CmdError::Cancelled
    }
}

impl From<ScriptError> for CmdError {
    fn from(e: ScriptError) -> Self {
        match e {
            ScriptError::Raised {
                kind,
                message,
                traceback,
            } => CmdError::Failed {
                kind,
                message,
                traceback,
            },
            ScriptError::Reentrant { origin } => CmdError::Reentrant { origin },
            ScriptError::Interrupted(_) => CmdError::Quit,
            ScriptError::Cancelled => CmdError::Cancelled,
            e @ (ScriptError::DepthExceeded { .. } | ScriptError::AsyncOutsideTask { .. }) => {
                CmdError::failed(ErrorKind::Internal, &e)
            }
        }
    }
}

/// An alias keeps its own call and documentation across changes to its target.
#[derive(Debug)]
pub struct Alias {
    pub target: CommandId,
    pub scale: Option<crate::keymap::map::PrefixScale>,
    /// Arguments interpreted against the current definition, as for a key binding.
    pub args: Option<Arc<[Value]>>,
    /// The action, without the inherited place.
    pub doc: Arc<str>,
}

#[derive(Clone)]
pub enum Handler {
    Sync(fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult),
    Each(fn(&mut SelCx<'_, '_>, &Args) -> CmdResult),
    /// Each poll is a segment.
    Async(fn(AsyncCx, Invocation, Args) -> LocalBoxFuture<'static, CmdResult>),
    Alias(Rc<Alias>),
    /// Load the package before invoking the command.
    Lazy(Rc<dyn LazyPackage>),
    Script {
        run: ScriptRef,
        per_selection: bool,
    },
}

impl fmt::Debug for Handler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Handler::Sync(_) => f.write_str("Handler::Sync"),
            Handler::Each(_) => f.write_str("Handler::Each"),
            Handler::Async(_) => f.write_str("Handler::Async"),
            Handler::Alias(alias) => f.debug_tuple("Handler::Alias").field(&alias.target).finish(),
            Handler::Lazy(package) => f.debug_tuple("Handler::Lazy").field(&package.name()).finish(),
            Handler::Script { run, per_selection } => write!(f, "Handler::Script({run:?}, {per_selection})"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CommandDef {
    /// Its id (assigned at registration; the value given is ignored).
    pub id: CommandId,
    pub name: Arc<str>,
    /// Its required documentation. Lua and extension registration check a first-line limit of 80 characters.
    pub doc: Arc<str>,
    pub kind: CommandKind,
    /// Resolve interactive arguments once, even for a per-selection handler.
    pub args: Arc<[ArgSpec]>,
    pub place: CommandPlace,
    /// Refusal on this system. Keep the definition so shared keymaps can still name it.
    pub unavailable: Option<Arc<str>>,
    pub flags: CmdFlags,
    pub delsel: Option<DelSel>,
    pub handler: Handler,
    pub owner: UnitId,
}

impl CommandDef {
    pub fn anywhere(name: &str, doc: &str, handler: Handler) -> CommandDef {
        Self::at(StaticPlace::Anywhere, name, doc, handler)
    }

    pub fn at(place: StaticPlace, name: &str, doc: &str, handler: Handler) -> CommandDef {
        let place = CommandPlace::from(place);
        let doc = if place == CommandPlace::Internal {
            place.document(doc)
        } else {
            Arc::from(doc)
        };
        Self::documented(place, name, doc, handler)
    }

    /// A command whose first sentence already describes its place.
    pub fn documented(place: CommandPlace, name: &str, doc: Arc<str>, handler: Handler) -> CommandDef {
        let kind = match handler {
            Handler::Each(_) => CommandKind::PerSelection,
            Handler::Script { per_selection, .. } if per_selection => CommandKind::PerSelection,
            _ => CommandKind::Once,
        };
        CommandDef {
            id: CommandId(0),
            name: Arc::from(name),
            doc,
            kind,
            args: Arc::from([]),
            place,
            unavailable: None,
            flags: CmdFlags::empty(),
            delsel: None,
            handler,
            owner: UnitId::default(),
        }
    }

    #[must_use]
    pub fn only_on(mut self, systems: &str, supported: bool) -> Self {
        self.unavailable = (!supported).then(|| Arc::from(format!("{} works on {systems} only", self.name)));
        self
    }

    pub fn offered(&self) -> bool {
        self.unavailable.is_none() && !self.flags.contains(CmdFlags::PLACEHOLDER)
    }

    #[must_use]
    pub fn with_flags(mut self, flags: CmdFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Call after [`Self::with_flags`], which replaces every flag.
    #[must_use]
    pub fn on_text(mut self) -> Self {
        self.flags |= CmdFlags::ACTS_ON_TEXT;
        self
    }

    pub fn is_yank(&self) -> bool {
        self.flags.contains(CmdFlags::YANK) || self.delsel == Some(DelSel::Yank)
    }

    pub(crate) fn needs_same_buffer(&self) -> bool {
        self.kind == CommandKind::PerSelection
            || self.delsel.is_some()
            || self.flags.intersects(
                CmdFlags::REQUIRES_WRITABLE
                    | CmdFlags::BUFFER_DIRECTORY
                    | CmdFlags::ACTS_ON_TEXT
                    | CmdFlags::KILL
                    | CmdFlags::YANK
                    | CmdFlags::UNDO,
            )
    }

    #[must_use]
    pub fn with_args(mut self, args: impl Into<Arc<[ArgSpec]>>) -> Self {
        self.args = args.into();
        self
    }

    /// Keep the ID reserved for the next definition.
    pub fn removed(id: CommandId, name: Arc<str>) -> CommandDef {
        CommandDef {
            id,
            doc: Arc::from(format!("`{name}` is not defined.")),
            name,
            kind: CommandKind::Once,
            args: Arc::from([]),
            place: CommandPlace::Anywhere,
            unavailable: None,
            flags: CmdFlags::PLACEHOLDER | CmdFlags::NO_HISTORY,
            delsel: None,
            handler: Handler::Sync(not_defined),
            owner: UnitId::default(),
        }
    }
}

fn not_defined(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let name = cx
        .editor()
        .reg
        .commands
        .get(inv.command)
        .map_or_else(|| Arc::from("command"), |d| Arc::clone(&d.name));
    Err(CmdError::user(format!("{name} is not defined")))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
