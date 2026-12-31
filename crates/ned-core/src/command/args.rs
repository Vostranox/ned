// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The dispatcher resolves interactive arguments once per invocation unless the caller supplies them.

use std::future::Future;
use std::ops::Range;
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{self, Either, LocalBoxFuture};
use ned_base::{BufferId, CancelToken, CommandId, Pos, PromptId, ScriptRef};
use ned_display::KeySeq;
use smallvec::SmallVec;

use super::def::{CmdError, CommandDef};
use super::invocation::{Invocation, Prefix};
use crate::cx::AsyncCx;
use crate::help::HelpTarget;
use crate::keymap::map::SlotKey;
use crate::prompt::annotation::Field;
use crate::registry::{Defs, RegisterError, Registrar};
use crate::value::{Callback, Handle, Value};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Initial {
    #[default]
    Empty,
    Region,
    Text(Arc<str>),
    /// Empty, and the input is a secret drawn as `*`s, kept out of history and the lossage.
    Masked,
}

#[derive(Clone, Debug)]
pub enum SourceSpec {
    Buffers {
        rows: Arc<[(BufferId, Arc<str>)]>,
        /// An additional answer returned as literal text.
        other: Option<Arc<str>>,
    },
    Static(Arc<[Arc<str>]>),
    Annotated(Arc<[Choice]>),
    /// An annotated list whose highlighted name previews in the editor. Clearing the selection or
    /// closing the picker restores the original view through the same callback with `None`.
    Live {
        choices: Arc<[Choice]>,
        preview: fn(&mut crate::Cx<'_>, PromptId, Option<&str>) -> crate::CmdResult,
    },
    /// Keep source order regardless of history. With no selection, return the typed text.
    Ordered(Arc<[Choice]>),
    Named(Arc<str>),
    Script(ScriptRef),
    /// Complete each value separately and return the whole input. Asynchronous sources
    /// use the whole query and cannot complete just the last value.
    Many {
        each: Box<SourceSpec>,
        /// The input the prompt starts from: the values already chosen, joined by [`MANY_SEPARATOR`].
        initial: Option<Arc<str>>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub name: Arc<str>,
    pub annotation: Arc<[Field]>,
    pub preview: Option<ChoicePreview>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoicePreview {
    Help(HelpTarget),
    Lines {
        file: PathBuf,
        /// The first and the last line, 1-based.
        lines: (u32, u32),
    },
}

impl Choice {
    pub fn new(name: impl Into<Arc<str>>, annotation: impl Into<Arc<[Field]>>) -> Choice {
        Choice {
            name: name.into(),
            annotation: annotation.into(),
            preview: None,
        }
    }

    #[must_use]
    pub fn with_help(mut self, help: HelpTarget) -> Choice {
        self.preview = Some(ChoicePreview::Help(help));
        self
    }

    #[must_use]
    pub fn with_lines(mut self, file: PathBuf, lines: (u32, u32)) -> Choice {
        self.preview = Some(ChoicePreview::Lines { file, lines });
        self
    }
}

pub const MANY_SEPARATOR: char = ',';

/// Spaces can be part of a command argument, including at either end of a field.
pub fn literal_fields(answer: &str) -> impl Iterator<Item = &str> {
    answer.split(MANY_SEPARATOR).filter(|value| !value.is_empty())
}

pub fn split_many(answer: &str) -> impl Iterator<Item = &str> {
    literal_fields(answer)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[derive(Clone, Debug)]
pub enum ArgSpec {
    PrefixRaw,
    /// The numeric prefix argument (1 without one).
    PrefixNum,
    /// The region, also when inactive.
    Region,
    ActiveRegion,
    Char,
    /// Like Char, but a control character cancels the interactive question.
    Delimiter,
    KeySeq,
    /// The clipboard's text (400 ms deadline, then the focus-in cache, then ned's own text).
    Clipboard,
    Text {
        prompt: Arc<str>,
        history: Option<Arc<str>>,
        initial: Initial,
    },
    File {
        prompt: Arc<str>,
        must_exist: bool,
        dir_only: bool,
    },
    /// A file to visit, optionally followed by a position or whole-line range.
    VisitFile {
        prompt: Arc<str>,
        must_exist: bool,
    },
    Buffer {
        prompt: Arc<str>,
        must_exist: bool,
    },
    Command {
        query: super::CommandQuery,
        prompt: Arc<str>,
    },
    Choose {
        prompt: Arc<str>,
        source: SourceSpec,
    },
    YesNo {
        prompt: Arc<str>,
    },
    Custom(Callback),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ArgValue {
    Prefix(Prefix),
    Number(i64),
    Region(Range<Pos>),
    NoRegion,
    Char(char),
    Keys(KeySeq),
    Text(Arc<str>),
    Path(PathBuf),
    /// A buffer ID. A new buffer's name is returned as `Text`.
    Buffer(BufferId),
    Command(CommandId),
    Bool(bool),
    Value(Value),
}

/// The resolved arguments of an invocation, in declaration order. `command.repeat` reuses them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args(pub SmallVec<[ArgValue; 2]>);

impl Args {
    pub fn get(&self, i: usize) -> Option<&ArgValue> {
        self.0.get(i)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl ArgValue {
    /// Lua receives `{4}` for a universal prefix and `4` for a typed number.
    pub fn to_value(&self, commands: &Defs<CommandId, CommandDef>) -> Value {
        match self {
            ArgValue::Prefix(p) => raw_prefix(*p),
            ArgValue::Number(n) => Value::Int(*n),
            ArgValue::Region(r) => Value::List(Rc::from([
                Value::Int(i64::try_from(r.start).unwrap_or(i64::MAX)),
                Value::Int(i64::try_from(r.end).unwrap_or(i64::MAX)),
            ])),
            ArgValue::NoRegion => Value::Nil,
            ArgValue::Char(c) => Value::Str(Arc::from(c.to_string())),
            ArgValue::Keys(k) => Value::Str(Arc::from(k.to_string())),
            ArgValue::Text(t) => Value::Str(Arc::clone(t)),
            ArgValue::Path(p) => Value::Str(Arc::from(ned_platform::path::shown(p).as_ref())),
            ArgValue::Buffer(b) => Value::Handle(Handle::Buffer(*b)),
            ArgValue::Command(c) => commands
                .get(*c)
                .map_or(Value::Nil, |def| Value::Str(Arc::clone(&def.name))),
            ArgValue::Bool(b) => Value::Bool(*b),
            ArgValue::Value(v) => v.clone(),
        }
    }
}

impl ArgValue {
    /// Use the script forms from [`ArgValue::to_value`]. Without a matching spec, keep the script value.
    pub fn of_value(
        spec: Option<&ArgSpec>,
        value: &Value,
        commands: &Defs<CommandId, CommandDef>,
    ) -> ArgValue {
        let fitted = match (spec, value) {
            (Some(ArgSpec::PrefixRaw), value) => prefix_of(value).map(ArgValue::Prefix),
            (Some(ArgSpec::PrefixNum), value) => prefix_of(value).map(|p| ArgValue::Number(p.numeric())),
            (Some(ArgSpec::Region | ArgSpec::ActiveRegion), Value::Nil) => Some(ArgValue::NoRegion),
            (Some(ArgSpec::Region | ArgSpec::ActiveRegion), Value::List(ends)) => match &ends[..] {
                [Value::Int(a), Value::Int(b)] if a <= b => {
                    let pos = |n: i64| usize::try_from(n).ok();
                    pos(*a).zip(pos(*b)).map(|(a, b)| ArgValue::Region(a..b))
                }
                _ => None,
            },
            (Some(ArgSpec::Char | ArgSpec::Delimiter), Value::Str(s)) => s.chars().next().map(ArgValue::Char),
            (Some(ArgSpec::KeySeq), Value::Str(s)) => match SlotKey::parse(s) {
                Ok(SlotKey::Keys(seq)) => Some(ArgValue::Keys(seq)),
                _ => None,
            },
            (Some(ArgSpec::File { .. } | ArgSpec::VisitFile { .. }), Value::Str(s)) => {
                Some(ArgValue::Path(PathBuf::from(&**s)))
            }
            (Some(ArgSpec::Command { .. }), Value::Str(s)) => commands.id(s).map(ArgValue::Command),
            (Some(ArgSpec::Buffer { .. }), Value::Handle(Handle::Buffer(b))) => Some(ArgValue::Buffer(*b)),
            (Some(ArgSpec::YesNo { .. }), Value::Bool(b)) => Some(ArgValue::Bool(*b)),
            (
                Some(
                    ArgSpec::Text { .. }
                    | ArgSpec::Choose { .. }
                    | ArgSpec::Clipboard
                    | ArgSpec::Buffer { .. },
                ),
                Value::Str(s),
            ) => Some(ArgValue::Text(Arc::clone(s))),
            _ => None,
        };
        fitted.unwrap_or_else(|| ArgValue::Value(value.clone()))
    }
}

fn prefix_of(value: &Value) -> Option<Prefix> {
    match value {
        Value::Nil => Some(Prefix::None),
        Value::Int(n) => Some(Prefix::Number(*n)),
        Value::Str(s) if &**s == "-" => Some(Prefix::Minus),
        Value::List(items) => match &items[..] {
            [Value::Int(n)] => Some(universal(*n)),
            _ => None,
        },
        _ => None,
    }
}

/// `{n}` as a prefix: `prefix.universal` repeated k times when n is 4ᵏ for k ≥ 1, else the number n.
fn universal(n: i64) -> Prefix {
    let (mut left, mut times) = (n, 0_u8);
    while left > 1 && left % 4 == 0 {
        left /= 4;
        times = times.saturating_add(1);
    }
    if left == 1 && times > 0 {
        Prefix::Universal(times)
    } else {
        Prefix::Number(n)
    }
}

fn raw_prefix(p: Prefix) -> Value {
    match p {
        Prefix::None => Value::Nil,
        Prefix::Universal(_) => Value::List(Rc::from([Value::Int(p.numeric())])),
        Prefix::Number(n) => Value::Int(n),
        Prefix::Minus => Value::Str(Arc::from("-")),
    }
}

pub(crate) async fn resolve_all(
    core: &AsyncCx,
    inv: &Invocation,
    specs: &[ArgSpec],
) -> Result<Args, CmdError> {
    resolve(core, inv, specs, None).await
}

/// The first compatible prompt takes `target`, so `act.at_point` can supply a native path
/// for file arguments and a display name for text.
pub async fn resolve_injecting(
    core: &AsyncCx,
    inv: &Invocation,
    specs: &[ArgSpec],
    target: impl Fn(&ArgSpec, &Defs<CommandId, CommandDef>) -> ArgValue,
) -> Result<Args, CmdError> {
    resolve(core, inv, specs, Some(&target)).await
}

type Injection<'a> = dyn Fn(&ArgSpec, &Defs<CommandId, CommandDef>) -> ArgValue + 'a;

async fn resolve(
    core: &AsyncCx,
    inv: &Invocation,
    specs: &[ArgSpec],
    mut target: Option<&Injection<'_>>,
) -> Result<Args, CmdError> {
    let mut args = Args::default();
    for spec in specs {
        inv.cancel.check()?;
        let takes = matches!(
            spec,
            ArgSpec::File { .. }
                | ArgSpec::VisitFile { .. }
                | ArgSpec::Text { .. }
                | ArgSpec::Buffer { .. }
                | ArgSpec::Command { .. }
                | ArgSpec::Choose { .. }
        );
        let value = match target {
            Some(inject) if takes => {
                target = None;
                core.read(|r| inject(spec, &r.editor().reg.commands))?
            }
            _ => resolve_one(core, inv, spec).await?,
        };
        args.0.push(value);
    }
    Ok(args)
}

async fn resolve_one(core: &AsyncCx, inv: &Invocation, spec: &ArgSpec) -> Result<ArgValue, CmdError> {
    match spec {
        ArgSpec::PrefixRaw => Ok(ArgValue::Prefix(inv.prefix)),
        ArgSpec::PrefixNum => Ok(ArgValue::Number(inv.prefix.numeric())),
        ArgSpec::Region | ArgSpec::ActiveRegion => {
            let active_only = matches!(spec, ArgSpec::ActiveRegion);
            let region = core.update(|cx| {
                let ed = cx.editor();
                crate::view::flushed_buffer_of(ed, inv.view).ok()?;
                let sels = &ed.views.get(inv.view)?.sels;
                if active_only && !sels.region.is_active() {
                    return None;
                }
                sels.region(sels.primary_index())
            })?;
            Ok(region.map_or(ArgValue::NoRegion, ArgValue::Region))
        }
        ArgSpec::Clipboard => {
            let read = crate::clipboard::read_text(core, ned_display::ClipSelection::Clipboard);
            let text = cancellable(&inv.cancel, read).await??;
            Ok(ArgValue::Text(text.unwrap_or_else(|| Arc::from(""))))
        }
        ArgSpec::Custom(Callback::Rust(f)) => {
            let f = Rc::clone(f);
            Ok(ArgValue::Value(core.update(|cx| f(cx, &[]))??))
        }
        // A task, so a Lua resolver may call async functions. Its token ties it to the invocation.
        ArgSpec::Custom(Callback::Script(f)) => Ok(ArgValue::Value(
            f.start(core, Vec::new(), inv.cancel.clone()).await?,
        )),
        prompting => {
            let resolver = core
                .read(|r| r.editor().reg.hooks.dispatch.args.clone())?
                .ok_or_else(|| CmdError::user("No prompt is available to read this argument"))?;
            let answer = resolver.resolve(core.clone(), inv.clone(), prompting.clone());
            cancellable(&inv.cancel, answer).await?
        }
    }
}

pub async fn cancellable<T>(token: &CancelToken, fut: impl Future<Output = T>) -> Result<T, CmdError> {
    let cancelled = pin!(token.cancelled());
    let fut = pin!(fut);
    match future::select(fut, cancelled).await {
        Either::Left((value, _)) => Ok(value),
        Either::Right(((), _)) => Err(CmdError::Cancelled),
    }
}

/// Run outside a borrow. Pair `InputGate::prompt_opened` with `prompt_closed`.
pub trait ArgResolver {
    fn resolve(
        &self,
        core: AsyncCx,
        inv: Invocation,
        spec: ArgSpec,
    ) -> LocalBoxFuture<'static, Result<ArgValue, CmdError>>;
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
