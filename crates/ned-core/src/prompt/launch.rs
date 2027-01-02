// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Launchers run in the prompt's origin window. Text commands stay in the prompt.
//! Resolving a launcher closes its prompt and follows parent links up to the first
//! prompt opened by a helper or the root.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ned_base::{BufferId, CommandId, FrameId, InvocationId, Pos, PromptId, ViewId};

use crate::command::CommandPlace;
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, CommandKind, Handler};
use crate::command::history::Repeatable;
use crate::command::invocation::Invocation;
use crate::cx::Cx;
use crate::edit::commit;
use crate::edit::open_tx::TxOwner;
use crate::editor::{Editor, RouteChange};
use crate::keymap::transient::{self, TransientId};
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// The commands that leave the prompt they were started from open when they finish: a name, or a name
    /// ending in `*` for every command whose name starts with what comes before it (`help.*` for the
    /// `help` group; `help*` also takes `helpers.run`). Any other command started from a prompt that the prompt
    /// did not bind closes that prompt, and the prompts it was started from, once it finished after it
    /// opened a prompt of its own or changed what the prompt's window shows.
    pub KEEP_OPEN: Vec<Arc<str>> = "prompt.keep_open", default keep_open(), scopes GLOBAL, flags PERSIST;
}

fn keep_open() -> Vec<Arc<str>> {
    ["help.*", "describe.*", "messages.show"]
        .into_iter()
        .map(Arc::from)
        .collect()
}

/// These commands act on the current buffer even though they run once per invocation.
const HELPER_NAMESPACES: &[&str] = &[
    "case",
    "clipboard",
    "complete",
    "completion",
    "cursors",
    "edit",
    "help",
    "isearch",
    "keyboard",
    "kill_ring",
    "macro",
    "mark",
    "modal",
    "move",
    "prefix",
    "prompt",
    "rect",
    "register",
    "replace",
    "search",
    "select",
    "undo",
];

/// What a launcher's first child starts from if it offers completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Carry {
    /// The parent's input as adapted by the child's completer.
    Input,
    /// A pivot's supplied or carried input.
    Text(Arc<str>),
}

#[derive(Clone, Debug)]
pub(crate) struct Launch {
    prompt: PromptId,
    origin: ViewId,
    carry: Option<Carry>,
}

impl Launch {
    /// Check the prompt's own bindings last because `own` may repeat the key lookup.
    pub(crate) fn of(
        ed: &Editor,
        view: ViewId,
        command: CommandId,
        own: impl FnOnce() -> bool,
    ) -> Option<Launch> {
        let (prompt, _) = ed.prompts.iter().find(|(_, p)| p.view == view)?;
        if !ed.reg.commands.get(command).is_some_and(launches) || own() {
            return None;
        }
        Some(Launch {
            prompt,
            origin: origin_window(ed, view)?,
            carry: (!super::buffer::is_secret(ed, prompt)).then_some(Carry::Input),
        })
    }

    /// A pivot's target always launches, but secret input never carries over.
    pub(crate) fn from_prompt(ed: &Editor, prompt: PromptId, carry: Carry) -> Option<Launch> {
        let view = ed.prompts.get(prompt)?.view;
        Some(Launch {
            prompt,
            origin: origin_window(ed, view)?,
            carry: (!super::buffer::is_secret(ed, prompt)).then_some(carry),
        })
    }

    pub(crate) fn origin(&self) -> ViewId {
        self.origin
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shown(BufferId, Pos);

#[derive(Debug)]
struct Running {
    prompt: PromptId,
    origin: ViewId,
    /// Input reserved for the first child, discarded if that child does not offer completion.
    carry: Option<Carry>,
    shown: Option<Shown>,
    opened: bool,
    /// Text commands keep their prompt open.
    stays: bool,
    repeat: Option<TransientId>,
    root: InvocationId,
    offset: usize,
}

#[derive(Debug, Default)]
struct Chains {
    running: HashMap<InvocationId, Running>,
    /// Original frame and stack position of each parked prompt.
    parked: Vec<(PromptId, FrameId, usize)>,
    /// Observers see invocations cancelled by chain resolution as successful.
    resolved: HashSet<InvocationId>,
    /// Defer resuming uncovered prompts until the whole chain closes.
    closing: bool,
}

fn chains(ed: &mut Editor) -> &mut Chains {
    ed.ext.get_or_default::<Chains>()
}

fn chains_ref(ed: &Editor) -> Option<&Chains> {
    ed.ext.get::<Chains>()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

/// Capture the window and chain depth before the invocation begins.
pub(crate) fn begin(cx: &mut Cx<'_>, inv: InvocationId, launch: Launch) {
    let asker = super::buffer::asker_inv(cx.editor(), launch.prompt);
    let (root, offset) = match asker {
        Some(asker) => {
            let depth = cx
                .runtime()
                .running
                .borrow()
                .get(asker)
                .map_or(1, |r| r.waiting().count());
            observed(cx.editor(), asker, depth)
        }
        None => (inv, 0),
    };
    let shown = shown(cx.editor(), launch.origin);
    chains(cx.editor()).running.insert(
        inv,
        Running {
            prompt: launch.prompt,
            origin: launch.origin,
            carry: launch.carry,
            shown,
            opened: false,
            stays: false,
            repeat: None,
            root,
            offset,
        },
    );
}

pub(crate) fn forget(ed: &mut Editor, inv: InvocationId) {
    if let Some(chains) = ed.ext.get_mut::<Chains>() {
        chains.running.remove(&inv);
    }
}

/// Observers see a launcher under its chain's root, with `depth` added to the depth at launch.
/// This lets jump history record one navigation for the whole chain.
pub(crate) fn observed(ed: &Editor, inv: InvocationId, depth: usize) -> (InvocationId, usize) {
    match chains_ref(ed).and_then(|c| c.running.get(&inv)) {
        Some(running) => (running.root, running.offset + depth),
        None => (inv, depth),
    }
}

pub(crate) fn resolved(ed: &Editor, inv: InvocationId) -> bool {
    chains_ref(ed).is_some_and(|c| c.resolved.contains(&inv))
}

pub(crate) fn forget_resolved(ed: &mut Editor, inv: InvocationId) {
    if let Some(chains) = ed.ext.get_mut::<Chains>() {
        chains.resolved.remove(&inv);
    }
}

/// For `command.execute`, `command` is the command it ran.
pub(crate) fn end(cx: &mut Cx<'_>, inv: InvocationId, command: CommandId, result: CmdResult) -> CmdResult {
    let Some(running) = cx
        .editor()
        .ext
        .get_mut::<Chains>()
        .and_then(|c| c.running.remove(&inv))
    else {
        return result;
    };
    let resolves = result.is_ok() && resolves(cx.editor(), command, &running);
    if let Some(repeat) = running.repeat {
        let ed = cx.editor();
        let prompt = ed.prompts.get(running.prompt).filter(|_| !resolves);
        let next = prompt.map_or(running.origin, |prompt| prompt.view);
        transient::move_to(ed, repeat, next);
    }
    if resolves {
        resolve_chain(cx, running.prompt);
        return result;
    }
    unpark(cx, running.prompt);
    resume_innermost(cx, running.prompt);
    // Keep the resumed parent's rows out of the failed launcher's rollback.
    commit::commit_owned(cx, TxOwner::Segment(inv));
    match result {
        // Quitting a child steps back to its parent silently.
        Err(CmdError::Quit) if cx.editor().prompts.contains_key(running.prompt) => Err(CmdError::Cancelled),
        other => other,
    }
}

/// Repeat keys go to the window if the launcher closed the prompt.
pub(crate) fn leaves_repeat(ed: &mut Editor, inv: InvocationId, id: TransientId) {
    if let Some(running) = ed.ext.get_mut::<Chains>().and_then(|c| c.running.get_mut(&inv)) {
        running.repeat = Some(id);
    }
}

fn resolves(ed: &mut Editor, command: CommandId, running: &Running) -> bool {
    if running.stays {
        return false;
    }
    let name = ed.reg.commands.get(command).map(|def| def.name.as_ref());
    if name.is_some_and(|name| keeps_open(&kept_names(ed, running.origin), name)) {
        return false;
    }
    let after = shown(ed, running.origin);
    let moved = match (running.shown, after) {
        (Some(before), Some(after)) => before != after,
        (_, after) => after.is_none(),
    };
    running.opened || moved
}

fn kept_names(ed: &Editor, origin: ViewId) -> Vec<Arc<str>> {
    let buffer = ed.views.get(origin).map(|v| v.buffer).unwrap_or_default();
    crate::option::opt(ed, KEEP_OPEN, buffer, origin)
}

fn keeps_open(names: &[Arc<str>], name: &str) -> bool {
    names.iter().any(|kept| match kept.strip_suffix('*') {
        Some(group) => name.starts_with(group),
        None => **kept == *name,
    })
}

fn resolve_chain(cx: &mut Cx<'_>, from: PromptId) {
    chains(cx.editor()).closing = true;
    let mut next = Some(from);
    let mut frame = None;
    while let Some(id) = next {
        let ed = cx.editor();
        let Some(prompt) = ed.prompts.get(id) else {
            break;
        };
        next = prompt.parent.filter(|_| prompt.launched);
        frame = frame.or_else(|| super::buffer::frame_of(ed, id));
        if let Some(asker) = super::buffer::asker_inv(ed, id) {
            chains(ed).resolved.insert(asker);
        }
        chains(ed).parked.retain(|(parked, _, _)| *parked != id);
        super::buffer::dismiss(cx, id);
    }
    chains(cx.editor()).closing = false;
    if let Some(frame) = frame {
        resume_frame(cx, frame);
    }
}

pub fn resolve_now(cx: &mut Cx<'_>, inv: InvocationId) -> bool {
    let Some(prompt) = launched_from(cx.editor(), inv) else {
        return false;
    };
    resolve_chain(cx, prompt);
    true
}

/// Command-name prompts don't count. The first child that counts consumes the input
/// even if it cannot take it.
/// This lets the command chosen through `command.execute` inherit the parent's input.
pub(crate) fn child_of(
    ed: &mut Editor,
    inv: InvocationId,
    counts: bool,
    takes: bool,
) -> Option<(PromptId, Option<Carry>)> {
    let prompt = launched_from(ed, inv)?;
    let running = chains(ed).running.get_mut(&inv)?;
    running.opened |= counts;
    let carry = if counts {
        running.carry.take().filter(|_| takes)
    } else {
        None
    };
    Some((prompt, carry))
}

pub fn launched_from(ed: &Editor, inv: InvocationId) -> Option<PromptId> {
    launching(ed, inv).filter(|prompt| ed.prompts.contains_key(*prompt))
}

/// Unlike [`launched_from`], this still identifies a closed prompt.
pub(crate) fn launching(ed: &Editor, inv: InvocationId) -> Option<PromptId> {
    Some(chains_ref(ed)?.running.get(&inv)?.prompt)
}

const PROMPT_CLOSED: &str = "The prompt was closed";

/// Run text, mode and interaction commands in the prompt that offered them.
/// If it closed, refuse the command to protect the window behind it.
pub fn placed(cx: &mut Cx<'_>, inv: &Invocation, command: CommandId) -> Result<Invocation, CmdError> {
    place(cx, inv, command, acts_in_prompt)
}

/// When repeating a window command, only text commands return to the prompt.
pub fn placed_again(cx: &mut Cx<'_>, inv: &Invocation, command: CommandId) -> Result<Invocation, CmdError> {
    place_repeat(cx, inv, command, acts_on_text)
}

/// A nested command takes its buffer from the view when it starts. Validate
/// the chosen destination after routing the repeat back to any prompt.
fn place_repeat(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    command: CommandId,
    there: fn(&CommandDef) -> bool,
) -> Result<Invocation, CmdError> {
    let at = place(cx, inv, command, there)?;
    let ed = cx.editor();
    if ed
        .reg
        .commands
        .get(command)
        .is_some_and(CommandDef::needs_same_buffer)
        && crate::view::buffer_of(ed, at.view)? != at.buffer
    {
        return Err(crate::edit::prepared::changed());
    }
    Ok(at)
}

fn place(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    command: CommandId,
    there: fn(&CommandDef) -> bool,
) -> Result<Invocation, CmdError> {
    let ed = cx.editor();
    let def = ed.reg.commands.get(command).filter(|def| there(def));
    let (Some(prompt), Some(def)) = (inv.prompt, def) else {
        return Ok(inv.clone());
    };
    let on_text = acts_on_text(def);
    let found = ed.prompts.get(prompt).map(|p| (p.view, p.buffer));
    let (view, buffer) = found.ok_or_else(|| CmdError::user(PROMPT_CLOSED))?;
    if let Some(running) = chains(ed).running.get_mut(&inv.id) {
        running.stays |= on_text && running.prompt == prompt;
    }
    unpark(cx, prompt);
    resume_innermost(cx, prompt);
    Ok(Invocation {
        view,
        buffer,
        ..inv.clone()
    })
}

/// Repeat in the prompt if it has a command of its own. Otherwise repeat the window's last command.
pub fn repeating(cx: &mut Cx<'_>, inv: &Invocation) -> Result<(Invocation, Repeatable), CmdError> {
    let ed = cx.editor();
    if inv.prompt.is_some_and(|prompt| !ed.prompts.contains_key(prompt)) {
        return Err(CmdError::user(PROMPT_CLOSED));
    }
    if let Some(ran) = inv
        .prompt
        .and_then(|id| super::buffer::repeatable(ed, id))
        .cloned()
    {
        return Ok((place_repeat(cx, inv, ran.0, acts_in_prompt)?, ran));
    }
    let ran = ed
        .cmdloop
        .outside
        .last_repeatable
        .clone()
        .ok_or_else(|| CmdError::user("There is nothing to repeat"))?;
    let at = placed_again(cx, inv, ran.0)?;
    Ok((at, ran))
}

/// The prompt the asker ran from, even if that prompt has since closed.
pub fn asked_from(cx: &mut Cx<'_>, id: PromptId) -> Option<PromptId> {
    let ed = cx.editor();
    let parent = ed.prompts.get(id)?.parent;
    let Some(asker) = super::buffer::asker_inv(ed, id) else {
        return parent;
    };
    let running = cx.runtime().running.borrow();
    running.get(asker)?.waiting().next()?.prompt
}

/// Parks `prompt` outside its frame's echo area while its child's launcher finishes.
pub(crate) fn park(ed: &mut Editor, prompt: PromptId) {
    let Some(frame) = super::buffer::frame_of(ed, prompt) else {
        return;
    };
    let Some(f) = ed.frames.get_mut(frame) else {
        return;
    };
    let Some(at) = f.echo.prompts.iter().position(|p| *p == prompt) else {
        return;
    };
    f.echo.prompts.remove(at);
    chains(ed).parked.push((prompt, frame, at));
    ed.routing_changed(RouteChange::Prompt);
}

pub(crate) fn unpark(cx: &mut Cx<'_>, prompt: PromptId) -> bool {
    let ed = cx.editor();
    let Some(chains) = ed.ext.get_mut::<Chains>() else {
        return false;
    };
    let Some(i) = chains.parked.iter().position(|(p, _, _)| *p == prompt) else {
        return false;
    };
    let (_, frame, at) = chains.parked.swap_remove(i);
    if !ed.prompts.contains_key(prompt) {
        return false;
    }
    if let Some(f) = ed.frames.get_mut(frame) {
        let at = at.min(f.echo.prompts.len());
        f.echo.prompts.insert(at, prompt);
    }
    ed.routing_changed(RouteChange::Prompt);
    true
}

/// A parked prompt gives its keys to the window until its launcher ends.
pub fn next_key_goes_to(ed: &Editor, prompt: Option<PromptId>, keys_in: Option<PromptId>) -> bool {
    keys_in == prompt || (keys_in.is_none() && prompt.is_some_and(|id| parked_frame(ed, id).is_some()))
}

pub(crate) fn parked_frame(ed: &Editor, prompt: PromptId) -> Option<FrameId> {
    chains_ref(ed)?
        .parked
        .iter()
        .find(|(p, _, _)| *p == prompt)
        .map(|(_, frame, _)| *frame)
}

pub(crate) fn forget_parked(ed: &mut Editor, prompt: PromptId) {
    if let Some(chains) = ed.ext.get_mut::<Chains>() {
        chains.parked.retain(|(p, _, _)| *p != prompt);
    }
}

pub(crate) fn closing(ed: &Editor) -> bool {
    chains_ref(ed).is_some_and(|c| c.closing)
}

fn resume_innermost(cx: &mut Cx<'_>, prompt: PromptId) {
    if let Some(frame) = super::buffer::frame_of(cx.editor(), prompt) {
        resume_frame(cx, frame);
    }
}

fn resume_frame(cx: &mut Cx<'_>, frame: FrameId) {
    if let Some(innermost) = super::buffer::innermost(cx.editor(), frame) {
        super::buffer::resume(cx, innermost);
    }
}

/// Follow nested prompts back to the outermost prompt's window.
pub(crate) fn origin_window(ed: &Editor, mut view: ViewId) -> Option<ViewId> {
    // Origins predate their prompts. The bound guards a broken chain.
    for _ in 0..=ed.prompts.len() {
        match ed.prompts.values().find(|p| p.view == view) {
            Some(prompt) => view = prompt.origin,
            None => return (ed.views.get(view)?.role != crate::view::ViewRole::Prompt).then_some(view),
        }
    }
    None
}

/// A synchronous handler may walk selections itself, so check the command kind.
pub fn launches(def: &CommandDef) -> bool {
    if def.flags.contains(CmdFlags::LAUNCHER) {
        return true;
    }
    !def.flags.contains(CmdFlags::ACTS_ON_TEXT)
        && def.kind == CommandKind::Once
        && !matches!(def.handler, Handler::Script { .. })
        && !def
            .name
            .split_once('.')
            .is_some_and(|(noun, _)| HELPER_NAMESPACES.contains(&noun))
}

fn acts_in_prompt(def: &CommandDef) -> bool {
    matches!(def.place, CommandPlace::Modes(_) | CommandPlace::States(_)) || acts_on_text(def)
}

fn acts_on_text(def: &CommandDef) -> bool {
    def.flags.contains(CmdFlags::ACTS_ON_TEXT) && !launches(def)
}

fn shown(ed: &mut Editor, view: ViewId) -> Option<Shown> {
    let buffer = ed.views.get(view)?.buffer;
    ed.flush(buffer);
    let head = ed.views.get(view)?.sels.primary().head;
    Some(Shown(buffer, head))
}
