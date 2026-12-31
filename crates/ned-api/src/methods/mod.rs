// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Typed methods share parameter and result types with the wire schema.
//! Offload large decodes and encodes to keep service worker polls short.

pub mod askpass;
pub mod buffer;
pub mod command;
pub mod core;
pub mod diagnostics;
pub mod editor;
pub mod file;
pub mod frame;
pub mod locations;
pub mod lua;
pub mod notify;
pub mod prompt;
pub mod reach;
pub mod selection;
pub mod shell;

use std::any::Any;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{BoxFuture, LocalBoxFuture};
use ned_api_proto::methods::Method;
use ned_base::{CallerId, CancelToken, CommandId, ErrorKind, FrameId, Kinded, ViewId, WireId};
use ned_core::api_registry::{ApiMethodErased, ApiView};
use ned_core::command::dispatch::ResolvedCall;
use ned_core::command::{Args, InvokeOrigin, Prefix};
use ned_core::edit::open_tx::Origin;
use ned_core::keymap::KeySeq;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CallError;
use ned_core::value::{Handle, Value};
use ned_core::{AsyncCx, CoreSender, Cx, Editor};
use ned_rpc::{Offload, RawJson, RpcError};
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::server::policy::{Caller, Policy};
use crate::server::question::Subject;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Exec {
    /// A view read may still need the core for path misses, pending loads or external text.
    View,
    /// A synchronous Rust call on the core through [`CoreSender::call`].
    Call,
    /// A core task through [`CoreSender::spawn_call`].
    Task,
    /// Serialized per caller without holding the input gate.
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSpec {
    pub name: &'static str,
    /// Shown in the schema and `ned call --help`.
    pub doc: &'static str,
    pub exec: Exec,
    /// The server audits agent mutations even when allowed.
    pub mutates: bool,
    /// The policy for agent callers when no profile names the method.
    pub agent: Policy,
}

#[derive(Clone)]
pub struct MethodCx {
    pub caller: Caller,
    /// The view of the batch the call started in.
    pub view: Arc<ApiView>,
    pub core: CoreSender,
    /// Cancelled when the call is cancelled or the connection drops.
    pub cancel: CancelToken,
    pub offload: Offload,
}

impl MethodCx {
    /// Cancellation prevents a queued change. Once `f` starts, the caller gets its result.
    pub(crate) async fn change<R: Send + 'static>(
        &self,
        origin: &'static str,
        f: impl FnOnce(&mut Cx<'_>) -> Result<R, RpcError> + Send + 'static,
    ) -> Result<R, RpcError> {
        let cancel = self.cancel.clone();
        self.core
            .call(origin, move |cx| {
                if cancel.commit() {
                    f(cx)
                } else {
                    Err(RpcError::cancelled())
                }
            })
            .await
            .map_err(gone)?
    }
}

pub trait ApiMethod: Send + Sync + 'static {
    fn spec(&self) -> MethodSpec;

    fn call(&self, cx: MethodCx, params: Option<RawJson>) -> BoxFuture<'static, Result<RawJson, RpcError>>;

    /// Under `Review`, `None` falls back to a prompt. A proposal may need approval
    /// before it runs, so defer its work until the future is polled.
    fn propose(
        &self,
        cx: MethodCx,
        params: Option<RawJson>,
    ) -> Option<BoxFuture<'static, Result<RawJson, RpcError>>> {
        let _ = (cx, params);
        None
    }

    /// An error refuses the call before any prompt. A subject requires confirmation even
    /// under `Allow` and before review. An `always` answer covers only that subject.
    /// Pin mutable selectors in `params` so execution uses the target the user approved.
    fn agent_check<'a>(
        &self,
        cx: MethodCx,
        params: &'a mut Option<RawJson>,
    ) -> BoxFuture<'a, Result<Option<Subject>, RpcError>> {
        let _ = (cx, params);
        Box::pin(async { Ok(None) })
    }
}

struct Erased {
    name: &'static str,
    method: Arc<dyn ApiMethod>,
}

impl ApiMethodErased for Erased {
    fn name(&self) -> &'static str {
        self.name
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub fn erase(method: impl ApiMethod) -> Box<dyn ApiMethodErased> {
    Box::new(Erased {
        name: method.spec().name,
        method: Arc::new(method),
    })
}

pub fn method_of(erased: &dyn ApiMethodErased) -> Option<&dyn ApiMethod> {
    erased
        .as_any()
        .downcast_ref::<Erased>()
        .map(|e| e.method.as_ref())
}

#[derive(Clone, Default)]
pub struct MethodTable {
    methods: FxHashMap<&'static str, Arc<dyn ApiMethod>>,
}

impl MethodTable {
    pub fn of(ed: &Editor) -> MethodTable {
        let methods = ed
            .reg
            .api_methods
            .iter()
            .filter_map(|erased| erased.as_any().downcast_ref::<Erased>())
            .map(|e| (e.name, Arc::clone(&e.method)))
            .collect();
        MethodTable { methods }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn ApiMethod>> {
        self.methods.get(name)
    }

    pub fn names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> = self.methods.keys().copied().collect();
        names.sort_unstable();
        names
    }
}

type Body<M> =
    fn(MethodCx, <M as Method>::Params) -> BoxFuture<'static, Result<<M as Method>::Result, RpcError>>;

type EncodedBody<M> = fn(MethodCx, <M as Method>::Params) -> BoxFuture<'static, Result<RawJson, RpcError>>;

type Check<M> =
    for<'a> fn(MethodCx, &'a mut <M as Method>::Params) -> BoxFuture<'a, Result<Option<Subject>, RpcError>>;

enum Run<M: Method> {
    /// Use only for small replies. Inline encoding can stall a service worker.
    Typed(Body<M>),
    Encoded(EncodedBody<M>),
}

struct Typed<M: Method> {
    exec: Exec,
    mutates: bool,
    agent: Policy,
    run: Run<M>,
    propose: Option<Body<M>>,
    check: Option<Check<M>>,
    _method: PhantomData<fn() -> M>,
}

impl<M> ApiMethod for Typed<M>
where
    M: Method + 'static,
    M::Params: Send,
    M::Result: Send,
{
    fn spec(&self) -> MethodSpec {
        MethodSpec {
            name: M::NAME,
            doc: M::DOC,
            exec: self.exec,
            mutates: self.mutates,
            agent: self.agent,
        }
    }

    fn call(&self, cx: MethodCx, params: Option<RawJson>) -> BoxFuture<'static, Result<RawJson, RpcError>> {
        match self.run {
            Run::Typed(body) => run_typed::<M>(body, cx, params),
            Run::Encoded(body) => Box::pin(async move {
                let params = decode_off::<M::Params>(&cx, params).await?;
                body(cx, params).await
            }),
        }
    }

    fn propose(
        &self,
        cx: MethodCx,
        params: Option<RawJson>,
    ) -> Option<BoxFuture<'static, Result<RawJson, RpcError>>> {
        self.propose.map(|body| run_typed::<M>(body, cx, params))
    }

    fn agent_check<'a>(
        &self,
        cx: MethodCx,
        params: &'a mut Option<RawJson>,
    ) -> BoxFuture<'a, Result<Option<Subject>, RpcError>> {
        let Some(check) = self.check else {
            return Box::pin(async { Ok(None) });
        };
        Box::pin(async move {
            let mut typed = decode_off::<M::Params>(&cx, params.clone()).await?;
            let subject = check(cx, &mut typed).await?;
            if subject.is_some() {
                *params = Some(encode(&typed)?);
            }
            Ok(subject)
        })
    }
}

fn run_typed<M>(
    body: Body<M>,
    cx: MethodCx,
    params: Option<RawJson>,
) -> BoxFuture<'static, Result<RawJson, RpcError>>
where
    M: Method + 'static,
    M::Params: Send,
    M::Result: Send,
{
    Box::pin(async move {
        let params = decode_off::<M::Params>(&cx, params).await?;
        let result = body(cx, params).await?;
        encode(&result)
    })
}

async fn decode_off<T>(cx: &MethodCx, params: Option<RawJson>) -> Result<T, RpcError>
where
    T: DeserializeOwned + Send + 'static,
{
    let raw = params.filter(|p| !p.is_null()).unwrap_or_else(empty_object);
    cx.offload.params(Some(raw), &cx.cancel).await
}

fn empty_object() -> RawJson {
    RawJson::encode(&serde_json::Map::new()).unwrap_or_else(|_| RawJson::null())
}

pub(crate) async fn encode_large<T, F>(cx: &MethodCx, bytes: usize, make: F) -> Result<RawJson, RpcError>
where
    T: Serialize,
    F: FnOnce() -> T + Send + 'static,
{
    cx.offload
        .run(bytes, &cx.cancel, move || encode(&make()))
        .await
        .map_err(|_| RpcError::cancelled())?
}

pub(crate) fn typed<M>(exec: Exec, mutates: bool, agent: Policy, run: Body<M>) -> Box<dyn ApiMethodErased>
where
    M: Method + 'static,
    M::Params: Send,
    M::Result: Send,
{
    erase(Typed::<M> {
        exec,
        mutates,
        agent,
        run: Run::Typed(run),
        propose: None,
        check: None,
        _method: PhantomData,
    })
}

pub(crate) fn encoded<M>(exec: Exec, agent: Policy, run: EncodedBody<M>) -> Box<dyn ApiMethodErased>
where
    M: Method + 'static,
    M::Params: Send,
    M::Result: Send,
{
    erase(Typed::<M> {
        exec,
        mutates: false,
        agent,
        run: Run::Encoded(run),
        propose: None,
        check: None,
        _method: PhantomData,
    })
}

pub(crate) fn reviewed<M>(
    exec: Exec,
    run: Body<M>,
    propose: Body<M>,
    check: Option<Check<M>>,
) -> Box<dyn ApiMethodErased>
where
    M: Method + 'static,
    M::Params: Send,
    M::Result: Send,
{
    erase(Typed::<M> {
        exec,
        mutates: true,
        agent: Policy::Review,
        run: Run::Typed(run),
        propose: Some(propose),
        check,
        _method: PhantomData,
    })
}

pub(crate) fn checked<M>(exec: Exec, mutates: bool, run: Body<M>, check: Check<M>) -> Box<dyn ApiMethodErased>
where
    M: Method + 'static,
    M::Params: Send,
    M::Result: Send,
{
    erase(Typed::<M> {
        exec,
        mutates,
        agent: Policy::Allow,
        run: Run::Typed(run),
        propose: None,
        check: Some(check),
        _method: PhantomData,
    })
}

pub(crate) fn focused_window(ed: &Editor) -> Option<(FrameId, ViewId)> {
    let frame = ed.focused_frame()?;
    let view = ned_core::view::ops::selected(ed, frame)?;
    Some((frame, view))
}

/// With `args: None`, the command prompts for its arguments.
pub(crate) fn invocation(
    command: CommandId,
    origin: InvokeOrigin,
    args: Option<Args>,
    prefix: Prefix,
    (frame, view): (FrameId, ViewId),
) -> ResolvedCall {
    ResolvedCall {
        command,
        keys: KeySeq::Keys(std::iter::empty().collect()),
        origin,
        input: Default::default(),
        args,
        prefix: Some(prefix),
        shift_translated: false,
        frame,
        view,
        press: None,
    }
}

/// Commit before waiting for publication so cancellation cannot hide the result
/// and the caller's next read sees the change.
pub(crate) async fn settled(core: &CoreSender, cancel: &CancelToken) {
    let _ = cancel.commit();
    core.published().await;
}

/// Keep the task alive after disconnect so the call's token can close the prompt.
/// Pass that token to the prompt's `Asker`.
pub(crate) async fn prompting<R: Send + 'static>(
    core: &CoreSender,
    caller: CallerId,
    f: impl FnOnce(AsyncCx) -> LocalBoxFuture<'static, R> + Send + 'static,
) -> Result<R, RpcError> {
    let task = tokio::spawn(core.spawn_call(Origin::Api(caller), f));
    task.await
        .map_err(|err| RpcError::internal(format!("the prompt's task failed: {err}")))?
        .map_err(gone)
}

/// Absent and null parameters decode as `{}`.
pub fn decode<T: DeserializeOwned>(params: Option<RawJson>) -> Result<T, RpcError> {
    match params.filter(|p| !p.is_null()) {
        Some(raw) => raw.decode().map_err(RpcError::invalid_params),
        None => serde_json::from_str("{}").map_err(RpcError::invalid_params),
    }
}

pub fn encode<T: Serialize>(value: &T) -> Result<RawJson, RpcError> {
    RawJson::encode(value).map_err(RpcError::internal)
}

pub fn failure<E: Kinded + std::fmt::Display>(err: &E) -> RpcError {
    RpcError::new(err.kind(), err.to_string())
}

pub fn gone(error: CallError) -> RpcError {
    match error {
        CallError::CoreGone => RpcError::new(ErrorKind::Internal, "the editor is shutting down"),
        CallError::NoReply => failure(&error),
    }
}

pub fn refused(kind: ErrorKind, message: impl Into<String>) -> RpcError {
    RpcError::new(kind, message)
}

pub fn to_json(value: &Value) -> serde_json::Value {
    use serde_json::Value as Json;
    match value {
        Value::Nil | Value::Script(_) => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(n) => Json::from(*n),
        Value::Num(n) => serde_json::Number::from_f64(*n).map_or(Json::Null, Json::Number),
        Value::Str(s) => Json::String(s.to_string()),
        Value::List(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Map(map) => Json::Object(map.iter().map(|(k, v)| (k.to_string(), to_json(v))).collect()),
        Value::Handle(handle) => handle_wire(handle).map_or(Json::Null, Json::from),
    }
}

fn handle_wire(handle: &Handle) -> Option<u64> {
    Some(match handle {
        Handle::Buffer(id) => id.to_wire(),
        Handle::View(id) => id.to_wire(),
        Handle::Frame(id) => id.to_wire(),
        Handle::Job(id) => id.to_wire(),
        Handle::Task(id) => id.to_wire(),
        Handle::Timer(id) => id.to_wire(),
        Handle::Terminal(id) => id.to_wire(),
        Handle::Prompt(id) => id.to_wire(),
        Handle::Session(id) => id.to_wire(),
        Handle::Anchor(..) | Handle::Payload(_) => return None,
    })
}

pub fn from_json(value: &serde_json::Value) -> Value {
    use serde_json::Value as Json;
    match value {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Num(n.as_f64().unwrap_or(f64::NAN)), Value::Int),
        Json::String(s) => Value::Str(Arc::from(s.as_str())),
        Json::Array(items) => Value::List(items.iter().map(from_json).collect::<Vec<_>>().into()),
        Json::Object(map) => Value::Map(Rc::new(
            map.iter()
                .map(|(k, v)| (Arc::from(k.as_str()), from_json(v)))
                .collect::<BTreeMap<_, _>>(),
        )),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    frame::install(reg)
}
