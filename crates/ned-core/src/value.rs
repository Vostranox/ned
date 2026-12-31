// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The script boundary keeps `ned-core` independent of `mlua`.
//! Script callbacks run only without an exclusive borrow of the editor. Inside `update`,
//! [`crate::cx::Cx::fire`] defers them until the borrow ends.

use std::collections::BTreeMap;
use std::fmt;
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{
    AnchorId, BufferId, CancelToken, ErrorKind, FrameId, JobId, Kinded, Payload, PromptId, ScriptRef,
    SessionId, TaskId, TermId, TimerId, ViewId,
};

use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::registry::{RegisterError, Registrar};

/// A handle to an editor object. Lua sees buffers, views and anchors as userdata with methods and
/// other handles as tables. `ned-api` uses wire ids, or `null` for anchors and payloads.
#[derive(Clone)]
pub enum Handle {
    Buffer(BufferId),
    View(ViewId),
    Frame(FrameId),
    Anchor(BufferId, AnchorId),
    Job(JobId),
    Task(TaskId),
    Timer(TimerId),
    Terminal(TermId),
    Prompt(PromptId),
    Session(SessionId),
    Payload(Payload),
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Handle::Buffer(id) => write!(f, "Buffer({id:?})"),
            Handle::View(id) => write!(f, "View({id:?})"),
            Handle::Frame(id) => write!(f, "Frame({id:?})"),
            Handle::Anchor(b, a) => write!(f, "Anchor({b:?}, {a:?})"),
            Handle::Job(id) => write!(f, "Job({id:?})"),
            Handle::Task(id) => write!(f, "Task({id:?})"),
            Handle::Timer(id) => write!(f, "Timer({id:?})"),
            Handle::Terminal(id) => write!(f, "Terminal({id:?})"),
            Handle::Prompt(id) => write!(f, "Prompt({id:?})"),
            Handle::Session(id) => write!(f, "Session({id:?})"),
            Handle::Payload(_) => f.write_str("Payload(..)"),
        }
    }
}

impl PartialEq for Handle {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Handle::Buffer(a), Handle::Buffer(b)) => a == b,
            (Handle::View(a), Handle::View(b)) => a == b,
            (Handle::Frame(a), Handle::Frame(b)) => a == b,
            (Handle::Anchor(a, x), Handle::Anchor(b, y)) => a == b && x == y,
            (Handle::Job(a), Handle::Job(b)) => a == b,
            (Handle::Task(a), Handle::Task(b)) => a == b,
            (Handle::Timer(a), Handle::Timer(b)) => a == b,
            (Handle::Terminal(a), Handle::Terminal(b)) => a == b,
            (Handle::Prompt(a), Handle::Prompt(b)) => a == b,
            (Handle::Session(a), Handle::Session(b)) => a == b,
            (Handle::Payload(a), Handle::Payload(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Clones share script registry slots. Bulk data never crosses as a `Value`.
#[derive(Clone, Default)]
pub enum Value {
    #[default]
    Nil,
    Bool(bool),
    Int(i64),
    Num(f64),
    Str(Arc<str>),
    List(Rc<[Value]>),
    Map(Rc<BTreeMap<Arc<str>, Value>>),
    Handle(Handle),
    Script(ScriptRef),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_buffer(&self) -> Option<BufferId> {
        match self {
            Value::Handle(Handle::Buffer(id)) => Some(*id),
            _ => None,
        }
    }

    /// The integer, if this is one (or an integral float with absolute value below `9.0e15`).
    pub fn as_int(&self) -> Option<i64> {
        match *self {
            Value::Int(i) => Some(i),
            Value::Num(n) if n.fract() == 0.0 && n.is_finite() && n.abs() < 9.0e15 => Some(n as i64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Value::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn is_nil(&self) -> bool {
        matches!(self, Value::Nil)
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Nil => f.write_str("nil"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Num(n) => write!(f, "{n}"),
            Value::Str(s) => write!(f, "{s:?}"),
            Value::List(items) => f.debug_list().entries(items.iter()).finish(),
            Value::Map(map) => f.debug_map().entries(map.iter()).finish(),
            Value::Handle(h) => write!(f, "{h:?}"),
            Value::Script(r) => write!(f, "{r:?}"),
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Num(a), Value::Num(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::List(a), Value::List(b)) => a == b,
            (Value::Map(a), Value::Map(b)) => a == b,
            (Value::Handle(a), Value::Handle(b)) => a == b,
            (Value::Script(a), Value::Script(b)) => a.same(b),
            _ => false,
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Value::Int(i)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(Arc::from(s))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SourceLoc {
    /// The file (a path, or a chunk name such as `init.lua`).
    pub file: Arc<str>,
    /// The 1-based line.
    pub line: u32,
}

impl SourceLoc {
    pub fn of(location: &'static Location<'static>) -> Self {
        Self {
            file: Arc::from(location.file()),
            line: location.line(),
        }
    }
}

impl fmt::Display for SourceLoc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScriptError {
    #[error("{message}")]
    Raised {
        kind: ErrorKind,
        message: Arc<str>,
        traceback: Option<Arc<str>>,
    },
    #[error("re-entered the editor from {origin}")]
    Reentrant { origin: SourceLoc },
    /// Deferred hooks may nest at most 16 levels deep.
    #[error("hook depth exceeded in {origin}")]
    DepthExceeded { origin: SourceLoc },
    /// Deferred hooks and transaction bodies run outside a task.
    #[error("async call outside a task in {origin}")]
    AsyncOutsideTask { origin: SourceLoc },
    /// The interrupt key as bound when the script stopped.
    #[error("interrupted ({0})")]
    Interrupted(String),
    #[error("cancelled")]
    Cancelled,
}

impl Kinded for ScriptError {
    fn kind(&self) -> ErrorKind {
        match self {
            ScriptError::Raised { kind, .. } => *kind,
            ScriptError::Reentrant { .. } => ErrorKind::Reentrant,
            ScriptError::DepthExceeded { .. } | ScriptError::AsyncOutsideTask { .. } => ErrorKind::Internal,
            ScriptError::Interrupted(_) => ErrorKind::Quit,
            ScriptError::Cancelled => ErrorKind::Cancelled,
        }
    }
}

pub type ScriptTask = LocalBoxFuture<'static, Result<Value, ScriptError>>;

pub trait ScriptFn {
    /// Synchronous calls can re-enter through `ned.*`. An exclusive borrow also trips a debug assertion.
    fn call(&self, core: &AsyncCx, args: Vec<Value>) -> Result<Value, ScriptError>;

    /// Starts the function as a task in a fresh coroutine, cooperatively cancelled through `cancel`.
    fn start(&self, core: &AsyncCx, args: Vec<Value>, cancel: CancelToken) -> ScriptTask;

    fn origin(&self) -> SourceLoc;
}

pub trait ScriptHost {
    /// The function behind `r`, or `None` when its slot was released or holds a non-function value.
    fn function(&self, r: &ScriptRef) -> Option<Rc<dyn ScriptFn>>;

    /// `name` identifies the load unit. Lua returns the chunk's first value.
    /// Run outside `update`. Lua rolls back the previous unit after compilation succeeds
    /// and before running the replacement.
    fn eval(&self, core: &AsyncCx, name: &str, source: &str) -> Result<Value, ScriptError> {
        let _ = (core, source);
        Err(ScriptError::Raised {
            kind: ErrorKind::Unsupported,
            message: Arc::from(format!("no script host evaluates `{name}`")),
            traceback: None,
        })
    }

    /// Check silently so a failed compilation leaves earlier units intact. Hosts that cannot
    /// check return true and let [`Self::eval`] report errors.
    fn compiles(&self, core: &AsyncCx, source: &str) -> bool {
        let _ = (core, source);
        true
    }
}

pub type RustCallback = Rc<dyn Fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>>;

/// [`Cx::fire`] runs Rust hooks inline and defers script hooks until the borrow ends.
/// In both cases the continuation runs after the hook.
#[derive(Clone)]
pub enum Callback {
    Rust(RustCallback),
    Script(Rc<dyn ScriptFn>),
}

impl fmt::Debug for Callback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Callback::Rust(_) => f.write_str("Callback::Rust"),
            Callback::Script(s) => write!(f, "Callback::Script({})", s.origin()),
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
