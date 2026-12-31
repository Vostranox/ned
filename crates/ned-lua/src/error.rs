// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned.Error` uses mlua's error metatable to preserve the error kind across the Lua
//! boundary. `err.kind` uses the same names as ned-api's `error.data.kind`.

use std::fmt;
use std::sync::Arc;

use mlua::{IntoLua, Lua, RegistryKey, Table};
use ned_base::{ErrorKind, Kinded};
use ned_core::edit::EditError;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{ScriptError, SourceLoc};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ApiError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        ApiError {
            kind,
            message: message.into(),
        }
    }
}

impl Kinded for ApiError {
    fn kind(&self) -> ErrorKind {
        self.kind
    }
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{error}")]
pub(crate) struct WithData {
    error: ApiError,
    data: Arc<RegistryKey>,
}

fn api_of(err: &mlua::Error) -> Option<&ApiError> {
    err.downcast_ref::<ApiError>()
        .or_else(|| err.downcast_ref::<WithData>().map(|with| &with.error))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("async call outside a task (wrap it in ned.spawn)")]
pub struct AsyncOutsideTask;

impl Kinded for AsyncOutsideTask {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

/// The chunk name of mlua's poll loop, the Lua function that runs an async Rust function.
const ASYNC_POLL: &str = "=__mlua_async_poll";

pub(crate) type Refusal = (ErrorKind, String);

pub(crate) fn refusal(err: &(impl Kinded + fmt::Display)) -> Refusal {
    (err.kind(), err.to_string())
}

pub(crate) fn killed() -> Refusal {
    (ErrorKind::NotFound, "the buffer was killed".to_owned())
}

/// Prefix argument errors with the Lua caller's location.
pub(crate) fn raise(lua: &Lua, kind: ErrorKind, message: impl fmt::Display) -> mlua::Error {
    mlua::Error::external(ApiError::new(kind, format!("{}{message}", caller(lua))))
}

pub(crate) fn invalid(lua: &Lua, message: impl fmt::Display) -> mlua::Error {
    raise(lua, ErrorKind::InvalidArgument, message)
}

pub(crate) fn raise_model(lua: &Lua, err: &(impl Kinded + fmt::Display)) -> mlua::Error {
    raise(lua, err.kind(), err)
}

/// A refusal as a Lua error once the editor borrow has ended.
pub(crate) fn raise_refusal(lua: &Lua, (kind, message): Refusal) -> mlua::Error {
    raise(lua, kind, message)
}

pub fn with_data(lua: &Lua, error: ApiError, data: mlua::Value) -> mlua::Result<mlua::Error> {
    Ok(match data {
        mlua::Nil => mlua::Error::external(error),
        data => mlua::Error::external(WithData {
            error,
            data: Arc::new(lua.create_registry_value(data)?),
        }),
    })
}

/// Omit the caller's location so a nested `ned.user_error` keeps its message alone.
pub(crate) fn failed(kind: ErrorKind, message: impl fmt::Display) -> mlua::Error {
    mlua::Error::external(ApiError::new(kind, message.to_string()))
}

pub fn from_kinded(err: impl Kinded + fmt::Display) -> mlua::Error {
    failed(err.kind(), err)
}

pub(crate) fn command_failed(err: &ned_core::CmdError) -> mlua::Error {
    failed(err.kind(), err)
}

pub(crate) fn interrupted() -> mlua::Error {
    command_failed(&ned_core::CmdError::Quit)
}

pub(crate) fn cancelled() -> mlua::Error {
    mlua::Error::external(ApiError::new(ErrorKind::Cancelled, "cancelled"))
}

pub(crate) fn as_lua(err: &ScriptError) -> mlua::Error {
    mlua::Error::external(as_api(err))
}

pub(crate) fn as_api(err: &ScriptError) -> ApiError {
    ApiError::new(err.kind(), err.to_string())
}

pub(crate) fn data_of(lua: &Lua, err: &mlua::Error) -> mlua::Result<mlua::Value> {
    match err.downcast_ref::<WithData>() {
        Some(with) => lua.registry_value(&with.data),
        None => Ok(mlua::Nil),
    }
}

/// Async calls raise a typed error, but Lua reports `coroutine.yield` across a Rust frame
/// only through a diagnostic string.
pub(crate) fn inside_transaction(err: mlua::Error) -> mlua::Error {
    if err.downcast_ref::<AsyncOutsideTask>().is_some() || is_refused_yield(&err) {
        let refused = EditError::AsyncInTransaction;
        return failed(refused.kind(), refused);
    }
    err
}

fn is_refused_yield(err: &mlua::Error) -> bool {
    match root(err) {
        mlua::Error::RuntimeError(text) => {
            let message = split_traceback(text).0;
            let diagnostic = message
                .split_once(": ")
                .filter(|(at, _)| {
                    at.rsplit_once(':')
                        .is_some_and(|(_, line)| line.parse::<u32>().is_ok())
                })
                .map_or(message, |(_, text)| text);
            matches!(
                diagnostic.trim_end(),
                "attempt to yield across a C-call boundary"
                    | "attempt to yield from outside a coroutine"
                    | "attempt to yield across C-call boundary"
            )
        }
        _ => false,
    }
}

/// Skip C frames and mlua's async poll loop to find the Lua caller.
pub(crate) fn caller(lua: &Lua) -> String {
    (1..)
        .map_while(|level| lua.inspect_stack(level, location))
        .find_map(|at| at)
        .unwrap_or_default()
}

pub(crate) fn caller_outside(lua: &Lua, chunk: &str) -> String {
    (1..)
        .map_while(|level| {
            lua.inspect_stack(level, |frame| {
                let inside = frame.source().source.as_deref() == Some(chunk);
                (!inside).then(|| location(frame)).flatten()
            })
        })
        .find_map(|at| at)
        .unwrap_or_default()
}

fn location(frame: &mlua::debug::Debug<'_>) -> Option<String> {
    let source = frame.source();
    if source.source.as_deref() == Some(ASYNC_POLL) {
        return None;
    }
    let line = frame.current_line()?;
    let file = source.short_src?;
    Some(format!("{file}:{line}: "))
}

/// An interrupt takes precedence over any error Lua raised while unwinding. A
/// nested API call can also return a typed quit after the interrupt has been spent.
pub(crate) fn call_error(
    core: &ned_core::AsyncCx,
    err: &mlua::Error,
    fired: bool,
    origin: &SourceLoc,
) -> ScriptError {
    if fired || api_of(err).is_some_and(|api| api.kind == ErrorKind::Quit) {
        return ScriptError::Interrupted(core.interrupt_key().to_string());
    }
    script_error(err, origin)
}

pub(crate) fn script_error(err: &mlua::Error, origin: &SourceLoc) -> ScriptError {
    if err.downcast_ref::<AsyncOutsideTask>().is_some() {
        return ScriptError::AsyncOutsideTask {
            origin: origin.clone(),
        };
    }
    let traceback = traceback_of(err);
    if let Some(api) = api_of(err) {
        return match api.kind {
            ErrorKind::Cancelled => ScriptError::Cancelled,
            kind => ScriptError::Raised {
                kind,
                message: Arc::from(api.message.as_str()),
                traceback,
            },
        };
    }
    let message = match root(err) {
        mlua::Error::RuntimeError(text) => split_traceback(text).0.to_owned(),
        mlua::Error::SyntaxError { message, .. } => message.clone(),
        mlua::Error::MemoryError(text) => format!("out of memory: {text}"),
        other => other.to_string(),
    };
    ScriptError::Raised {
        kind: kind_of(err),
        message: Arc::from(message.trim_end()),
        traceback,
    }
}

pub(crate) fn kind_of(err: &mlua::Error) -> ErrorKind {
    if let Some(api) = api_of(err) {
        return api.kind;
    }
    match root(err) {
        mlua::Error::SyntaxError { .. }
        | mlua::Error::BadArgument { .. }
        | mlua::Error::FromLuaConversionError { .. }
        | mlua::Error::UserDataTypeMismatch => ErrorKind::InvalidArgument,
        mlua::Error::MemoryError(_) => ErrorKind::TooLarge,
        _ => ErrorKind::Internal,
    }
}

fn root(mut err: &mlua::Error) -> &mlua::Error {
    while let Some(cause) = parent(err) {
        err = cause;
    }
    err
}

fn parent(err: &mlua::Error) -> Option<&mlua::Error> {
    match err {
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => Some(cause),
        _ => None,
    }
}

/// mlua appends tracebacks to Lua error messages but stores them separately for Rust callbacks.
fn traceback_of(err: &mlua::Error) -> Option<Arc<str>> {
    let mut at = err;
    loop {
        match at {
            mlua::Error::CallbackError { traceback, .. } => return Some(Arc::from(traceback.trim_end())),
            mlua::Error::RuntimeError(text) => return split_traceback(text).1.map(Arc::from),
            _ => at = parent(at)?,
        }
    }
}

/// Keep the traceback from the prelude's `xpcall`. The second traceback only shows
/// where the prelude re-raised the error.
fn split_traceback(text: &str) -> (&str, Option<&str>) {
    const MARK: &str = "\nstack traceback:";
    let Some(at) = text.find(MARK) else {
        return (text, None);
    };
    let traceback = &text[at + 1..];
    let first = traceback.find(MARK).map_or(traceback, |next| &traceback[..next]);
    (&text[..at], Some(first.trim_end()))
}

fn error_field(lua: &Lua, (err, key): (mlua::Value, mlua::LuaString)) -> mlua::Result<mlua::Value> {
    let mlua::Value::Error(err) = err else {
        return Ok(mlua::Nil);
    };
    match &*key.as_bytes() {
        b"kind" => kind_of(&err).as_str().into_lua(lua),
        b"message" => match api_of(&err) {
            Some(api) => api.message.as_str().into_lua(lua),
            None => match root(&err) {
                // `err.message` must omit both mlua's prefix and the Lua traceback.
                mlua::Error::RuntimeError(text) => split_traceback(text).0.trim_end().into_lua(lua),
                other => other.to_string().into_lua(lua),
            },
        },
        b"data" => data_of(lua, &err),
        _ => Ok(mlua::Nil),
    }
}

fn new_error(lua: &Lua, spec: Table) -> mlua::Result<mlua::Value> {
    let kind = match spec.get::<Option<String>>("kind")? {
        Some(name) => ErrorKind::from_name(&name).ok_or_else(|| {
            raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("unknown error kind `{name}`"),
            )
        })?,
        None => ErrorKind::User,
    };
    let message = spec.get::<Option<String>>("message")?.unwrap_or_default();
    let raised = with_data(lua, ApiError { kind, message }, spec.get("data")?)?;
    Ok(mlua::Value::Error(Box::new(raised)))
}

fn user_error(_: &Lua, message: String) -> mlua::Result<()> {
    Err(mlua::Error::external(ApiError::new(ErrorKind::User, message)))
}

/// The shared error metatable is protected by `__metatable`, so use the state API.
#[allow(
    unsafe_code,
    reason = "mlua's error metatable is reachable only through the C API"
)]
fn index_errors(lua: &Lua) -> mlua::Result<()> {
    let probe = mlua::Value::Error(Box::new(mlua::Error::runtime("probe")));
    let index = lua.create_function(error_field)?;
    // SAFETY: `exec_raw` pushes the probe error and the function and runs the closure in protected mode;
    // `lua_getmetatable` pushes the probe's metatable (mlua's one for every error value) or nothing, and
    // the closure pops what it pushed; `exec_raw` pops the arguments.
    unsafe {
        lua.exec_raw::<()>((probe, index), |state| {
            if mlua::ffi::lua_getmetatable(state, -2) != 0 {
                mlua::ffi::lua_pushvalue(state, -2);
                mlua::ffi::lua_setfield(state, -2, c"__index".as_ptr());
                mlua::ffi::lua_pop(state, 1);
            }
        })
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::api::install_with(reg, "Error", |vm| {
        let lua = vm.lua();
        index_errors(lua)?;
        vm.set("Error", lua.create_function(new_error)?)?;
        vm.set("user_error", lua.create_function(user_error)?)
    })
}
