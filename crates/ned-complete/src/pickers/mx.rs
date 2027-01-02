// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The palette lists commands available at the invocation site with their effective keys.
//! Show all and help include commands for other contexts on the current system.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::FutureExt;
use futures_util::future::{LocalBoxFuture, Shared};
use ned_base::{AnchorId, CancelToken, CommandId, Pos, PromptId, ViewId};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdFlags, CmdResult, CommandContext, CommandDef, CommandEnd, CommandPlace,
    CommandQuery, Handler, Invocation, InvokeOrigin, PostInvocationHook, Prefix, StaticPlace,
};
use ned_core::help::{HelpKind, HelpTarget, summary};
use ned_core::keymap::describe::KeyNames;
use ned_core::list::index::Target;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{self, Asker, RUN_COMMAND_LABEL};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskScope, defer::ScriptCall};
use ned_core::value::{ScriptError, ScriptFn, ScriptTask, SourceLoc, Value};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::{Gravity, RegionState, Selection, SelectionSet};
use rustc_hash::FxHashMap;

use crate::preview::HelpPreview;
use crate::session::{self, Choice, PickerContext, PickerDef, SessionSpec};
use crate::source::fixed::StaticSource;
use crate::source::{
    Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver, modes,
};

pub const NAME: &str = "mx";
const MAP: &str = "picker:commands";
const SEARCH_MAP: &str = "picker:commands-with-search";
const TOGGLE: &str = "command.toggle_show_all";

ned_core::declare_options! {
    /// Offer all commands when the run-command prompt opens. Toggle the list in the prompt with
    /// `\<picker:commands>\[command.toggle_show_all]`.
    pub SHOW_ALL: bool = "command.show_all", default false, scopes GLOBAL, flags PERSIST;
}

/// Holding the original `Arc` lets the palette check for unchanged documentation by pointer.
/// Resolve keys in documentation on each open because bindings depend on buffer state.
#[derive(Default)]
struct Summaries(FxHashMap<CommandId, Summary>);

struct Summary {
    doc: Arc<str>,
    sentence: Arc<str>,
    keyed: bool,
    made: Option<(Option<String>, Candidate)>,
}

impl Summary {
    fn of(doc: &Arc<str>) -> Summary {
        let sentence = summary(doc);
        Summary {
            doc: Arc::clone(doc),
            keyed: sentence.contains("\\[") || sentence.contains("\\<"),
            sentence: Arc::from(sentence),
            made: None,
        }
    }

    fn candidate(&mut self, name: &Arc<str>, key: Option<String>, named: &mut KeyNames<'_>) -> Candidate {
        if let Some((with, candidate)) = &self.made
            && *with == key
        {
            return candidate.clone();
        }
        let doc = match self.keyed.then(|| named.substitute(&self.sentence)) {
            Some(Cow::Owned(named)) => Arc::from(named),
            Some(Cow::Borrowed(_)) | None => Arc::clone(&self.sentence),
        };
        let fields: Arc<[Field]> = key
            .as_deref()
            .map(Field::key)
            .into_iter()
            .chain([Field::doc(doc)])
            .collect();
        let page = HelpTarget::new(HelpKind::Command, Arc::clone(name));
        let candidate = Candidate::new(Arc::clone(name))
            .with_fields(fields)
            .with_target(Target::Help(page));
        if !self.keyed {
            self.made = Some((key, candidate.clone()));
        }
        candidate
    }
}

fn command_candidates(
    ed: &Editor,
    here: Option<&CommandContext>,
    named: &mut KeyNames<'_>,
    summaries: &mut Summaries,
) -> Vec<Candidate> {
    let mut candidates = Vec::with_capacity(summaries.0.len() + ed.reg.modes.len());
    // Skip unavailable commands before resolving live predicates and the keymaps in their docs.
    // The feed still filters aliases and commands supplied by other sources.
    for (id, def) in ed.reg.commands.iter() {
        // Removal leaves a placeholder at the same ID. Keep summaries across changes of context only.
        if !def.offered() {
            summaries.0.remove(&id);
            continue;
        }
        if here.is_some_and(|here| !here.accepts(def)) {
            continue;
        }
        let entry = summaries.0.entry(id).or_insert_with(|| Summary::of(&def.doc));
        if !Arc::ptr_eq(&entry.doc, &def.doc) {
            *entry = Summary::of(&def.doc);
        }
        candidates.push(entry.candidate(&def.name, named.bound_key(&def.name), named));
    }
    let modes = modes::mode_rows(ed, &candidates);
    candidates.extend(modes);
    candidates
}

struct Commands {
    view: ViewId,
    name: &'static str,
}

impl Source for Commands {
    fn name(&self) -> &str {
        self.name
    }

    fn category(&self) -> Category {
        Category::Command
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let view = self.view;
        defer_keys(cx, move |core| {
            if req.cancel.is_cancelled() {
                return Ok(());
            }
            let mut summaries =
                core.update(|cx| std::mem::take(cx.editor().ext.get_or_default::<Summaries>()))?;
            let commands = core.read(|r| {
                let ed = r.editor();
                let here = req
                    .picker
                    .and_then(|id| session::by_id(ed, id)?.command_context(ed));
                command_candidates(ed, here, &mut KeyNames::live(r, core, view), &mut summaries)
            })?;
            core.update(|cx| {
                *cx.editor().ext.get_or_default::<Summaries>() = summaries;
                deliver(cx, sink.clone(), CandidateBatch(commands));
            })?;
            Ok(())
        });
        Ok(())
    }
}

/// Live bindings can call Lua. Resolve them after the editor borrow ends, still on the
/// opening turn, so the first-frame wait is spent on matching the rows.
fn defer_keys(cx: &mut Cx<'_>, lookup: impl Fn(&AsyncCx) -> CmdResult + 'static) {
    cx.defer(ScriptCall {
        cb: Rc::new(KeyLookup(lookup)),
        args: Vec::new(),
        then: None,
    });
}

struct KeyLookup<F>(F);

impl<F: Fn(&AsyncCx) -> CmdResult> ScriptFn for KeyLookup<F> {
    fn call(&self, core: &AsyncCx, _args: Vec<Value>) -> Result<Value, ScriptError> {
        (self.0)(core).map_err(|err| err.into_script(core.interrupt_key()))?;
        Ok(Value::Nil)
    }

    fn start(&self, _core: &AsyncCx, _args: Vec<Value>, _cancel: CancelToken) -> ScriptTask {
        let origin = self.origin();
        Box::pin(async move { Err(ScriptError::AsyncOutsideTask { origin }) })
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc::of(std::panic::Location::caller())
    }
}

fn build(_cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    Ok(SessionSpec {
        preview: Some(Rc::new(HelpPreview::new(ctx.view))),
        ..command_prompt(ctx.view, NAME, RUN_COMMAND_LABEL.into())
    })
}

fn command_prompt(view: ViewId, name: &'static str, label: Arc<str>) -> SessionSpec {
    let source: Rc<dyn Source> = Rc::new(Commands { view, name });
    SessionSpec {
        keyed_source: Some(Rc::new({
            let source = Rc::clone(&source);
            move |_| Some(Rc::clone(&source))
        })),
        require_match: true,
        history: Some(Arc::from(ned_core::prompt::history::COMMANDS)),
        ..SessionSpec::new(label, source)
    }
}

/// Target discovery belongs to the prompt. Source refreshes share the same VFS lookup.
type TargetStates = Shared<LocalBoxFuture<'static, Vec<&'static str>>>;

pub(crate) fn reader(
    cx: &mut Cx<'_>,
    prompt: PromptId,
    origin: ViewId,
    query: &CommandQuery,
    label: &Arc<str>,
) -> Result<SessionSpec, CmdError> {
    let view = match query {
        CommandQuery::All => origin,
        _ => execution_view(cx, prompt, query)?,
    };
    let mut spec = if session::picker_defined(cx.editor(), NAME) {
        session::build_named(cx, view, NAME)?
    } else {
        command_prompt(view, "commands", Arc::clone(label))
    };
    spec.prompt = Arc::clone(label);
    if *query == CommandQuery::All {
        return Ok(spec);
    }
    match spec.keymap.as_deref() {
        Some(super::prompt::SEARCH_MAP) => spec.keymap = Some(Arc::from(SEARCH_MAP)),
        None => {
            spec.keymap =
                Some(prompt::buffer::asked_map(cx.editor(), prompt).unwrap_or_else(|| Arc::from(MAP)))
        }
        _ => {}
    }
    Ok(spec)
}

fn execution_view(cx: &mut Cx<'_>, prompt: PromptId, query: &CommandQuery) -> Result<ViewId, CmdError> {
    let vfs = cx.services().vfs.clone();
    let ed = cx.editor();
    let p = ed.prompts.get(prompt).cloned().ok_or_else(session::no_session)?;
    let mut here = ed
        .buffers
        .get_mut(p.buffer)
        .and_then(|b| b.ext.remove::<CommandContext>())
        .ok_or_else(session::no_session)?;
    let view = here.view;
    let buffer = ed.views.get(view).ok_or_else(session::no_session)?.buffer;
    ed.flush(buffer);
    let pending = command_places(ed, &mut here, query);
    let ext = &mut ed.buffers.get_mut(p.buffer).ok_or_else(session::no_session)?.ext;
    ext.insert(here);
    if let Some((targets, known)) = pending {
        let states = async move {
            let mut states = crate::act::target_states(&targets.resolve(vfs.as_ref()).await);
            states.retain(|state| !known.contains(state));
            states
        };
        ext.insert(states.boxed_local().shared());
    }
    Ok(view)
}

/// Help and the picker share the initial list. Only the picker waits for filesystem targets.
pub(crate) fn command_places(
    ed: &Editor,
    here: &mut CommandContext,
    query: &CommandQuery,
) -> Option<(crate::act::Targets, Vec<&'static str>)> {
    let prompt = prompt::buffer::of_view(ed, here.view);
    here.show_all = session::option::<bool>(ed, SHOW_ALL.name).unwrap_or_default();
    if let Some(name) = prompt.and_then(|id| session::picker_at_prompt(ed, id)) {
        here.add_state("picker");
        if let Some(situation) = super::prompt::situation(name) {
            here.add_state(situation);
        }
    }
    if *query != CommandQuery::Here {
        return None;
    }
    let targets = crate::act::targets_at(ed, ed.views.get(here.view)?.buffer, here.view, prompt);
    let known = targets.known_states();
    for state in &known {
        here.add_state(state);
    }
    Some((targets, known))
}

/// Start with the known commands while a slow path check resolves the remaining actions.
pub(crate) fn start(
    cx: &mut Cx<'_>,
    prompt: PromptId,
    source: Rc<dyn Source>,
    narrow: Option<char>,
    req: SourceRequest,
    sink: CandidateSink,
) {
    let Some(p) = cx.editor().prompts.get(prompt).cloned() else {
        return;
    };
    let targets = cx
        .editor()
        .buffers
        .get(p.buffer)
        .and_then(|b| b.ext.get::<TargetStates>())
        .cloned();
    let add_states = move |cx: &mut Cx<'_>, states: Vec<&'static str>| {
        let Some(b) = cx.editor().buffers.get_mut(p.buffer) else {
            return false;
        };
        // Several source runs can be awaiting the same lookup.
        if b.ext.remove::<TargetStates>().is_none() || states.is_empty() {
            return false;
        }
        let Some(here) = b.ext.get_mut::<CommandContext>() else {
            return false;
        };
        for state in states {
            here.add_state(state);
        }
        true
    };
    let Some(targets) = targets else {
        return session::start_source(cx, &source, narrow, req, sink);
    };
    // Only a pending filesystem lookup needs a task. A ready target must let the
    // source prepare its rows before the opening turn yields to redisplay.
    if let Some(states) = targets.clone().now_or_never() {
        add_states(cx, states);
        return session::start_source(cx, &source, narrow, req, sink);
    }
    session::start_source(cx, &source, narrow, req.clone(), sink);
    cx.spawn(TaskScope::Detached, "complete.command_places", move |core| {
        Box::pin(async move {
            if let Some(id) = req.picker
                && let Ok(states) = resolve_targets(&core, p.view, &req, targets).await
                && !req.cancel.is_cancelled()
            {
                let _ = core.update(|cx| {
                    session::with_session(cx, id, |cx, s| {
                        s.set_target_progress(None);
                        if add_states(cx, states) {
                            s.refresh_candidates(cx);
                        } else {
                            s.render(cx);
                        }
                    })
                });
            }
        })
    });
}

async fn resolve_targets(
    core: &AsyncCx,
    view: ViewId,
    req: &SourceRequest,
    targets: TargetStates,
) -> Result<Vec<&'static str>, CmdError> {
    if let Some(id) = req.picker {
        req.cancel.check()?;
        let progress = core.read(|r| {
            KeyNames::live(r, core, view)
                .substitute(r"Checking target… \[prompt.abort] to cancel")
                .into_owned()
        })?;
        core.update(|cx| {
            session::with_session(cx, id, |cx, s| {
                s.set_target_progress(Some(&progress));
                s.render(cx);
            })
        })?;
    }
    ned_core::command::cancellable(&req.cancel, targets).await
}

/// Apply the invocation site's rules to aliases and custom command sources too.
pub(crate) fn filter(ed: &Editor, here: &CommandContext, candidates: &mut Vec<Candidate>) {
    candidates.retain_mut(|candidate| {
        let Some(def) =
            ned_core::help::command_named(ed, candidate.text.trim()).and_then(|id| ed.reg.commands.get(id))
        else {
            return false;
        };
        if !here.accepts(def) {
            return false;
        }
        if here.offers(&def.place) {
            return true;
        }
        candidate.dimmed = true;
        let documented_internal = def.place == CommandPlace::Internal
            && candidate.fields.as_deref().is_some_and(|fields| {
                fields
                    .iter()
                    .any(|f| f.is_doc() && f.text.starts_with("Internal: "))
            });
        if !documented_internal && let Some(place) = def.place.description() {
            let mut fields = vec![Field::doc(place)];
            if let Some(original) = &candidate.fields {
                fields.extend(original.iter().cloned());
            } else if let Some(note) = &candidate.annotation {
                fields.push(Field::doc(note.clone()));
            }
            *candidate = candidate.clone().with_fields(fields.into());
        }
        true
    });
}

fn toggle_show_all(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    let here = ed
        .buffers
        .get_mut(inv.buffer)
        .and_then(|b| b.ext.get_mut::<CommandContext>())
        .ok_or_else(|| CmdError::user("Open the run-command prompt first"))?;
    here.show_all = !here.show_all;
    let id = session::of_invocation(ed, inv).ok_or_else(session::no_session)?;
    session::with_session(cx, id, |cx, s| s.refresh_candidates(cx));
    Ok(())
}

pub const COMPLEX_KEPT: usize = 100;

/// History retains arguments for replay, so hiding masked text in the label alone is unsafe.
#[derive(Clone, Debug)]
struct Complex {
    command: CommandId,
    prefix: Prefix,
    args: Args,
    shown: Arc<str>,
}

#[derive(Default)]
struct ComplexHistory(VecDeque<Complex>);

/// The palette's own history entry would only name the command it ran.
const EXECUTE: &str = "command.execute";

fn prompted(specs: &[ArgSpec]) -> bool {
    specs.iter().any(|spec| {
        matches!(
            spec,
            ArgSpec::Text { .. }
                | ArgSpec::File { .. }
                | ArgSpec::VisitFile { .. }
                | ArgSpec::Buffer { .. }
                | ArgSpec::Command { .. }
                | ArgSpec::Choose { .. }
                | ArgSpec::Custom(_)
        )
    })
}

fn shown_arg(ed: &Editor, value: &ArgValue) -> Option<String> {
    Some(match value {
        ArgValue::Text(text) => format!("{text:?}"),
        ArgValue::Path(path) => format!("{:?}", path.display().to_string()),
        ArgValue::Buffer(b) => format!("{:?}", ed.buffers.get(*b).map_or("", |b| b.name())),
        ArgValue::Command(c) => ed.reg.commands.get(*c).map(|d| d.name.to_string())?,
        ArgValue::Number(n) => n.to_string(),
        ArgValue::Char(c) => format!("{c:?}"),
        ArgValue::Bool(b) => b.to_string(),
        _ => return None,
    })
}

struct RecordComplex;

impl PostInvocationHook for RecordComplex {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let ed = cx.editor();
        // After `command.execute` this is the command it ran.
        let Some((command, prefix, args)) = &ended.repeatable else {
            return;
        };
        if prompt::buffer::in_secret(ed, ended.inv) {
            return;
        }
        let Some(def) = ed.reg.commands.get(*command) else {
            return;
        };
        // Some handlers read a character or string after dispatch and supply it for replay.
        let resolved = def.args.is_empty()
            && def.place != CommandPlace::Internal
            && matches!(args.0.as_slice(), [ArgValue::Char(_) | ArgValue::Text(_)]);
        if &*def.name == EXECUTE || !(prompted(&def.args) || resolved) {
            return;
        }
        let mut shown = Vec::new();
        match prefix {
            Prefix::None => {}
            Prefix::Minus => shown.push("-1 (minus)".to_owned()),
            Prefix::Number(n) => shown.push(n.to_string()),
            Prefix::Universal(_) => shown.push(format!("({})", prefix.numeric())),
        }
        shown.push(def.name.to_string());
        shown.extend(args.0.iter().filter_map(|a| shown_arg(ed, a)));
        let shown: Arc<str> = Arc::from(shown.join(" "));
        let history = &mut ed.ext.get_or_default::<ComplexHistory>().0;
        history.retain(|c| c.shown != shown);
        history.push_front(Complex {
            command: *command,
            prefix: *prefix,
            args: args.clone(),
            shown,
        });
        history.truncate(COMPLEX_KEPT);
    }
}

fn history_pick(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let candidates: Vec<Candidate> = core.update(|cx| {
            let ed = cx.editor();
            ed.ext
                .get::<ComplexHistory>()
                .map(|h| h.0.iter().map(|c| Candidate::new(Arc::clone(&c.shown))).collect())
                .unwrap_or_default()
        })?;
        if candidates.is_empty() {
            return Err(CmdError::user("There is no command to repeat"));
        }
        let source = StaticSource::new("command-history", Category::Command, candidates);
        let spec = SessionSpec {
            require_match: true,
            sort: session::SortOrder::Store,
            ..SessionSpec::new("Command: ", Rc::new(source))
        };
        let Choice::Candidate(chosen) = session::pick(&core, Asker::of(&inv), spec).await? else {
            return Ok(());
        };
        // The displayed text is unique because recording replaces any earlier identical row.
        let complex = core.update(|cx| {
            cx.editor()
                .ext
                .get::<ComplexHistory>()
                .and_then(|h| h.0.iter().find(|c| c.shown == chosen.text).cloned())
        })?;
        let Some(complex) = complex else {
            return Ok(());
        };
        let mut at = core.update(|cx| prompt::launch::placed_again(cx, &inv, complex.command))??;
        at.prefix = complex.prefix;
        run_nested(
            &core,
            &at,
            complex.command,
            InvokeOrigin::Repeat,
            Some(complex.args),
        )
        .await
    })
}

/// The anchors of a view's cursors: each head and mark, so the edits of one cursor's run move the others.
fn anchor_cursors(ed: &mut Editor, inv: &Invocation) -> Vec<(AnchorId, Option<AnchorId>)> {
    ed.flush(inv.buffer);
    let sels: Vec<Selection> = ed
        .views
        .get(inv.view)
        .map(|v| v.sels.as_slice().to_vec())
        .unwrap_or_default();
    let Some(b) = ed.buffers.get_mut(inv.buffer) else {
        return Vec::new();
    };
    let anchors = b.derived().anchors;
    sels.iter()
        .map(|s| {
            let head = anchors.create(s.head, Gravity::Right);
            (head, s.mark.map(|m| anchors.create(m, Gravity::Left)))
        })
        .collect()
}

/// Update the anchors even after a command that moved the cursor without editing.
fn follow(ed: &mut Editor, inv: &Invocation, cursor: &mut (AnchorId, Option<AnchorId>)) {
    ed.flush(inv.buffer);
    let Some(now) = ed.views.get(inv.view).map(|v| *v.sels.primary()) else {
        return;
    };
    let Some(b) = ed.buffers.get_mut(inv.buffer) else {
        return;
    };
    let anchors = b.derived().anchors;
    anchors.set(cursor.0, now.head);
    match (now.mark, cursor.1) {
        (Some(mark), Some(anchor)) => anchors.set(anchor, mark),
        (Some(mark), None) => cursor.1 = Some(anchors.create(mark, Gravity::Left)),
        (None, Some(anchor)) => {
            anchors.release(anchor);
            cursor.1 = None;
        }
        (None, None) => {}
    }
}

fn anchored(ed: &Editor, inv: &Invocation, cursor: (AnchorId, Option<AnchorId>)) -> Option<Selection> {
    let anchors = ed.buffers.get(inv.buffer)?.anchors();
    let head: Pos = anchors.pos(cursor.0)?;
    Some(Selection {
        head,
        mark: cursor.1.and_then(|m| anchors.pos(m)),
        goal: None,
    })
}

fn select(ed: &mut Editor, inv: &Invocation, sels: &[Selection]) {
    let (Some(v), Some(first)) = (ed.views.get_mut(inv.view), sels.first()) else {
        return;
    };
    let mut set = SelectionSet::new(first.head);
    set.set(0, *first);
    for s in &sels[1..] {
        set.add(*s);
    }
    set.set_region(RegionState::Inactive);
    v.sels = set;
}

fn repeat_at_cursors(core: AsyncCx, mut inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let newest = core.update(|cx| {
            cx.editor()
                .ext
                .get::<ComplexHistory>()
                .and_then(|h| h.0.front().cloned())
        })?;
        let Some(complex) = newest else {
            return Err(CmdError::user("There is no command to repeat"));
        };
        let spec = ArgSpec::YesNo {
            prompt: Arc::from(format!("{} for all cursors?", complex.shown)),
        };
        if prompt::ask(&core, Asker::of(&inv), &spec, None).await? != ArgValue::Bool(true) {
            return Ok(());
        }
        let (mut cursors, primary) = core.update(|cx| {
            let ed = cx.editor();
            let cursors = anchor_cursors(ed, &inv);
            let primary = ed.views.get(inv.view).map_or(0, |v| v.sels.primary_index());
            (cursors, primary)
        })?;
        inv.prefix = complex.prefix;
        let mut result = Ok(());
        for cursor in cursors.iter_mut().rev() {
            let alone = core.update(|cx| anchored(cx.editor(), &inv, *cursor))?;
            let Some(alone) = alone else { continue };
            core.update(|cx| select(cx.editor(), &inv, &[alone]))?;
            result = run_nested(
                &core,
                &inv,
                complex.command,
                InvokeOrigin::Repeat,
                Some(complex.args.clone()),
            )
            .await;
            if result.is_err() {
                break;
            }
            core.update(|cx| follow(cx.editor(), &inv, cursor))?;
        }
        core.update(|cx| {
            let ed = cx.editor();
            // Build the set from the primary first. SelectionSet keeps it through sorting and merging.
            if primary < cursors.len() {
                cursors.swap(0, primary);
            }
            let sels: Vec<Selection> = cursors.iter().filter_map(|c| anchored(ed, &inv, *c)).collect();
            select(ed, &inv, &sels);
            if let Some(b) = ed.buffers.get_mut(inv.buffer) {
                let anchors = b.derived().anchors;
                for (head, mark) in &cursors {
                    anchors.release(*head);
                    if let Some(mark) = mark {
                        anchors.release(*mark);
                    }
                }
            }
        })?;
        result
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    session::child_map(reg, MAP, session::SESSION_MAP);
    // A process-backed override keeps refinement without adding the toggle to other searches.
    session::child_map(reg, SEARCH_MAP, MAP);
    session::child_map(reg, SEARCH_MAP, super::prompt::SEARCH_MAP);
    reg.command(CommandDef::at(
        StaticPlace::States(&[MAP]),
        TOGGLE,
        "In the command picker (`\\[command.execute]`): switch between runnable commands and all commands.",
        Handler::Sync(toggle_show_all),
    ))?;
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    reg.post_invocation(Rc::new(RecordComplex));
    reg.command(
        CommandDef::anywhere(
            "command.history_pick",
            "Choose a command run before with arguments a prompt read, the newest first, and run it again \
             with them.",
            Handler::Async(history_pick),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(
        CommandDef::at(
            StaticPlace::States(&["multiple-cursors"]),
            "cursors.repeat_command",
            "With several cursors (`cursors.mark_next`): run the last command whose arguments a prompt read \
             again at every cursor, each alone in turn, after a confirmation.",
            Handler::Async(repeat_at_cursors),
        )
        .with_flags(CmdFlags::NO_REPEAT | CmdFlags::REQUIRES_WRITABLE)
        .on_text(),
    )?;
    Ok(())
}
