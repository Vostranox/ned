// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `act.at_point` runs an action on the thing at point or the highlighted candidate.
//! Only `prompt.*` commands stay in the prompt. Other actions on a candidate run in its origin window.

use std::sync::Arc;

use smallvec::SmallVec;

use ned_base::KeymapId;
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation,
    resolve_injecting,
};
use ned_core::help::keyed_summary;
use ned_core::keymap::describe::{self, KeyNames};
use ned_core::keymap::map::{self, SlotKey, ancestors, holds_in};
use ned_core::keymap::resolve::{self, Outcome};
use ned_core::keymap::{Binding, CommandCall, Key, KeySeq, LookupOpts};
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{self, Asker, RUN_COMMAND_LABEL};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, Cx, Editor};
use ned_text::Decoration;

use futures_util::future::LocalBoxFuture;

use super::actions::{self, CYCLE, HELP};
use super::things::{Kind, Thing, things_of};
use crate::session::{self, Choice};

const HIGHLIGHT_NAMESPACE: &str = "act.target";

const HIGHLIGHT_FACE: &str = "highlight";

const MAPS: [(&str, &str, &[&str]); 8] = [
    (
        "actions",
        "The actions on any thing act.at_point acts on, under every kind's map.",
        &[],
    ),
    (
        "actions:file",
        "The actions on a file act.at_point acts on.",
        &["actions"],
    ),
    (
        "actions:dir",
        "The actions on a directory act.at_point acts on: a file's and the searches in it.",
        &["actions:file"],
    ),
    (
        "actions:buffer",
        "The actions on a buffer act.at_point acts on.",
        &["actions"],
    ),
    (
        "actions:command",
        "The actions on a command act.at_point acts on.",
        &["actions"],
    ),
    (
        "actions:location",
        "The actions on a place in a file act.at_point acts on: a grep hit, a compiler's FILE:LINE.",
        &["actions"],
    ),
    (
        "actions:url",
        "The actions on a URL act.at_point acts on.",
        &["actions"],
    ),
    (
        "actions:symbol",
        "The actions on the identifier act.at_point acts on.",
        &["actions"],
    ),
];

enum Chosen {
    Cycle,
    Run(CommandCall),
}

/// List the other targets in the order `act.cycle` reaches them.
pub(crate) fn indicator(things: &[Thing], at: usize) -> String {
    let thing = &things[at];
    let others: Vec<&str> = things[at + 1..]
        .iter()
        .chain(&things[..at])
        .map(|t| t.kind.name())
        .collect();
    let shadowed = if others.is_empty() {
        String::new()
    } else {
        format!("({})", others.join(", "))
    };
    format!("Act on {}{shadowed} ‘{}’", thing.kind.name(), thing.shown())
}

fn map_of(ed: &Editor, kind: Kind) -> Result<KeymapId, CmdError> {
    ed.reg
        .keymaps
        .id(kind.map())
        .ok_or_else(|| CmdError::user(format!("No keymap {}", kind.map())))
}

struct Reading<'a> {
    things: &'a [Thing],
    at: usize,
    view: ned_base::ViewId,
    /// Whether the keys read are part of a secret, which no message names.
    masked: bool,
}

impl Reading<'_> {
    fn offers(&self, command: &str) -> bool {
        match command {
            CYCLE => self.things.len() > 1,
            _ => actions::acts_on(command, &self.things[self.at]),
        }
    }

    fn refuse(&self, core: &AsyncCx, keys: &mut SmallVec<[Key; 4]>, binding: Binding) -> CmdResult {
        let typed = KeySeq::Keys(std::mem::take(keys));
        let said = if matches!(binding, Binding::Command(call) if &*call.name == CYCLE) {
            "Nothing else here to act on".to_owned()
        } else {
            let thing = &self.things[self.at];
            let (kind, shown) = (thing.kind.name(), thing.shown());
            if self.masked {
                format!("Nothing to do for {kind} ‘{shown}’")
            } else {
                format!("{typed}: nothing to do for {kind} ‘{shown}’")
            }
        };
        core.update(|cx| cx.editor().message(said))?;
        Ok(())
    }
}

enum Found {
    Command(CommandCall, KeymapId),
    Prefix,
    Undefined,
    NotHere(Binding),
    Unbound,
}

/// A rejected binding lets inherited maps try, but blocks fallback to the window.
/// A hidden binding stops inheritance. An undefined binding also blocks the window.
fn lookup(cx: &mut Cx<'_>, map: KeymapId, keys: &[Key], reading: &Reading<'_>) -> Found {
    let chain: SmallVec<[KeymapId; 8]> = std::iter::once(map).chain(ancestors(cx.editor(), map)).collect();
    let mut refused = None;
    'maps: for start in chain {
        let mut at = start;
        for (i, key) in keys.iter().enumerate() {
            let mut binding = cx
                .editor()
                .reg
                .keymaps
                .get(at)
                .and_then(|km| km.lookup(*key))
                .cloned();
            while let Some(Binding::When(inner, condition)) = binding {
                if !holds_in(cx, &condition.predicate, Some(reading.view)) {
                    if let Some(otherwise) = condition.otherwise {
                        binding = Some(*otherwise);
                        continue;
                    }
                    refused.get_or_insert(*inner);
                    continue 'maps;
                }
                binding = Some(*inner);
            }
            let last = i + 1 == keys.len();
            match binding {
                Some(Binding::Command(call)) if last => {
                    if reading.offers(&call.name) {
                        return Found::Command(call, start);
                    }
                    refused.get_or_insert(Binding::Command(call));
                }
                Some(Binding::Prefix(_)) if last => return Found::Prefix,
                Some(Binding::Prefix(prefix)) => at = prefix,
                Some(Binding::Undefined) => return Found::Undefined,
                Some(Binding::Hide) => break 'maps,
                _ => continue 'maps,
            }
        }
    }
    refused.map_or(Found::Unbound, Found::NotHere)
}

async fn read_chosen(
    core: &AsyncCx,
    inv: &Invocation,
    map: KeymapId,
    reading: &Reading<'_>,
    label: &str,
) -> Result<Chosen, CmdError> {
    let hint = core.update(|cx| help_hint(cx, map, reading))?;
    let mut keys: SmallVec<[Key; 4]> = SmallVec::new();
    loop {
        let key = if keys.is_empty() {
            prompt::read_key_hinted(core, Asker::of(inv), label, &hint).await?
        } else {
            let typed = KeySeq::Keys(keys.iter().copied().collect());
            prompt::read_key(core, Asker::of(inv), &format!("{label} {typed}-")).await?
        };
        keys.push(key);
        let found = core.update(|cx| lookup(cx, map, &keys, reading))?;
        let call = match found {
            Found::Prefix => continue,
            Found::Command(call, _) => call,
            Found::Undefined => {
                let typed = KeySeq::Keys(keys.iter().copied().collect());
                return Err(undefined(&typed, reading));
            }
            Found::NotHere(binding) => {
                reading.refuse(core, &mut keys, binding)?;
                continue;
            }
            Found::Unbound => match window_binding(core, inv, map, reading, &mut keys).await? {
                Some(call) => call,
                None => continue,
            },
        };
        let chosen = match &*call.name {
            CYCLE => Chosen::Cycle,
            HELP => read_from_help(core, inv, map, reading).await?,
            _ => Chosen::Run(call),
        };
        // A window binding or a command typed by name can bypass the action maps.
        match chosen {
            Chosen::Run(call) if !actions::takes_argument(&call.name, &reading.things[reading.at]) => {
                reading.refuse(core, &mut keys, Binding::Command(call))?;
            }
            _ => return Ok(chosen),
        }
    }
}

/// A prefix keeps its keys. A self-inserting key clears them. Both keep the prompt open.
async fn window_binding(
    core: &AsyncCx,
    inv: &Invocation,
    map: KeymapId,
    reading: &Reading<'_>,
    keys: &mut SmallVec<[Key; 4]>,
) -> Result<Option<CommandCall>, CmdError> {
    let opts = LookupOpts {
        transients: false,
        ..LookupOpts::default()
    };
    let found = core.read(|r| resolve::lookup(r, core, inv.view, keys, opts))?;
    let typed = KeySeq::Keys(keys.iter().copied().collect());
    let id = match found.outcome {
        Outcome::Prefix => return Ok(None),
        Outcome::Command(id) => id,
        Outcome::Aborted => return Err(CmdError::Quit),
        Outcome::Undefined | Outcome::Unknown(_) => {
            return Err(undefined(&typed, reading));
        }
    };
    let name = core.read(|r| r.editor().reg.commands.get(id).map(|d| Arc::clone(&d.name)))?;
    let name = name.ok_or_else(|| undefined(&typed, reading))?;
    match &*name {
        "command.execute" => {
            let mut states = actions::target_states(std::slice::from_ref(&reading.things[reading.at]));
            if reading.offers(CYCLE) {
                states.push(actions::MULTIPLE);
            }
            let spec = ArgSpec::Command {
                query: ned_core::command::CommandQuery::InMap {
                    map,
                    states: states.into(),
                },
                prompt: Arc::from(RUN_COMMAND_LABEL),
            };
            match prompt::ask(core, Asker::of(inv), &spec, None).await? {
                ArgValue::Command(id) => {
                    let name = core.read(|r| r.editor().reg.commands.get(id).map(|d| Arc::clone(&d.name)))?;
                    Ok(name.map(called))
                }
                _ => Err(CmdError::user("No command")),
            }
        }
        "prompt.abort" => Err(CmdError::Quit),
        quit if quit.starts_with("keyboard.quit") => Err(CmdError::Quit),
        "edit.self_insert" => {
            core.update(|cx| cx.editor().message("Not an action"))?;
            keys.clear();
            Ok(None)
        }
        _ => Ok(Some(called(name))),
    }
}

fn undefined(keys: &KeySeq, reading: &Reading<'_>) -> CmdError {
    CmdError::user(resolve::undefined_text(keys, reading.masked))
}

fn called(name: Arc<str>) -> CommandCall {
    CommandCall {
        name,
        args: None,
        prefix: None,
        repeat: None,
    }
}

struct Row {
    keys: Vec<String>,
    call: CommandCall,
    doc: String,
    map: Arc<str>,
}

/// Resolve each key as if typed so help respects shadowing and conditions in the invoking window.
fn commands_here(
    cx: &mut Cx<'_>,
    map: KeymapId,
    reading: &Reading<'_>,
) -> Vec<(KeySeq, CommandCall, KeymapId)> {
    let chain: SmallVec<[KeymapId; 8]> = std::iter::once(map).chain(ancestors(cx.editor(), map)).collect();
    let mut seen: Vec<SmallVec<[Key; 4]>> = Vec::new();
    let mut out = Vec::new();
    for at in chain {
        for entry in describe::bindings(cx.editor(), at) {
            let SlotKey::Keys(KeySeq::Keys(keys)) = entry.at else {
                continue;
            };
            if seen.contains(&keys) {
                continue;
            }
            seen.push(keys.clone());
            if let Found::Command(call, from) = lookup(cx, map, &keys, reading)
                && cx.editor().reg.commands.unavailable(&call.name).is_none()
            {
                out.push((KeySeq::Keys(keys), call, from));
            }
        }
    }
    out
}

fn help_hint(cx: &mut Cx<'_>, map: KeymapId, reading: &Reading<'_>) -> String {
    commands_here(cx, map, reading)
        .into_iter()
        .find(|(_, call, _)| &*call.name == HELP)
        .map_or_else(String::new, |(keys, ..)| format!("{keys} actions"))
}

fn rows(cx: &mut Cx<'_>, map: KeymapId, reading: &Reading<'_>) -> Vec<Row> {
    let chain: SmallVec<[KeymapId; 8]> = std::iter::once(map).chain(ancestors(cx.editor(), map)).collect();
    let mut rows: Vec<(usize, Row)> = Vec::new();
    for (keys, call, from) in commands_here(cx, map, reading) {
        if &*call.name == HELP {
            continue;
        }
        let typed = keys.to_string();
        if let Some((_, row)) = rows.iter_mut().find(|(_, row)| row.call == call) {
            row.keys.push(typed);
            continue;
        }
        let ed = cx.editor();
        let commands = &ed.reg.commands;
        let doc = commands.id(&call.name).and_then(|id| commands.get(id));
        let group = ed.reg.keymaps.get(from).map(|km| Arc::clone(&km.name));
        let row = Row {
            keys: vec![typed],
            doc: doc
                .map(|def| keyed_summary(&mut KeyNames::here(ed), &def.doc))
                .unwrap_or_default(),
            map: group.unwrap_or_default(),
            call,
        };
        rows.push((chain.iter().position(|&m| m == from).unwrap_or(0), row));
    }
    rows.sort_by_key(|(group, _)| *group);
    rows.into_iter().map(|(_, row)| row).collect()
}

fn row_texts(rows: &[Row]) -> Vec<String> {
    let keys: Vec<String> = rows.iter().map(|row| row.keys.join(", ")).collect();
    let width = keys.iter().map(|k| k.chars().count()).max().unwrap_or(0);
    rows.iter()
        .zip(keys)
        .map(|(row, keys)| format!("{keys:<pad$}{}", row.call.name, pad = width + 1))
        .collect()
}

fn row_candidates(rows: &[Row], texts: &[String]) -> Vec<crate::source::Candidate> {
    rows.iter()
        .zip(texts)
        .map(|(row, text)| {
            crate::source::Candidate::new(text.as_str())
                .with_fields(Arc::from([Field::doc(row.doc.as_str())]))
                .with_group(Arc::clone(&row.map))
        })
        .collect()
}

/// Unmatched input is a command name.
async fn read_from_help(
    core: &AsyncCx,
    inv: &Invocation,
    map: KeymapId,
    reading: &Reading<'_>,
) -> Result<Chosen, CmdError> {
    let rows = core.update(|cx| rows(cx, map, reading))?;
    let texts = row_texts(&rows);
    let default = rows
        .iter()
        .zip(&texts)
        .find(|(row, _)| row.keys.iter().any(|k| k == "RET"))
        .map(|(_, text)| Arc::from(text.as_str()));
    let candidates = row_candidates(&rows, &texts);
    let source =
        crate::source::fixed::StaticSource::new("act-keys", crate::source::Category::Text, candidates);
    let spec = session::SessionSpec {
        sort: session::SortOrder::Store,
        default,
        ..session::SessionSpec::new("Command: ", std::rc::Rc::new(source))
    };
    let chosen = match session::pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(candidate) => candidate.text,
        Choice::Input(text) => text,
    };
    let call = match texts.iter().position(|text| **text == *chosen) {
        Some(at) => rows[at].call.clone(),
        None => {
            let name = chosen.trim();
            core.read(|r| r.editor().reg.commands.id(name))?
                .ok_or_else(|| CmdError::user(format!("No command {name}")))?;
            called(Arc::from(name))
        }
    };
    Ok(match &*call.name {
        CYCLE => Chosen::Cycle,
        _ => Chosen::Run(call),
    })
}

struct Highlight {
    buffer: ned_base::BufferId,
    id: ned_base::DecorId,
}

impl Highlight {
    fn show(cx: &mut Cx<'_>, thing: &Thing) -> Option<Highlight> {
        let (buffer, version, range) = thing.bounds.clone()?;
        let ed = cx.editor();
        ed.flush(buffer);
        if ed.buffers.get(buffer)?.version() != version {
            return None;
        }
        let ns = ned_core::decor::namespace(ed, HIGHLIGHT_NAMESPACE);
        let face = ed.reg.faces.id(HIGHLIGHT_FACE)?;
        let b = ed.buffers.get_mut(buffer)?;
        let id = b.derived().decor.add(ns, Decoration::highlight(range, face));
        Some(Highlight { buffer, id })
    }

    fn hide(self, cx: &mut Cx<'_>) {
        let ed = cx.editor();
        let ns = ned_core::decor::namespace(ed, HIGHLIGHT_NAMESPACE);
        if let Some(b) = ed.buffers.get_mut(self.buffer) {
            b.derived().decor.remove(ns, self.id);
        }
    }
}

async fn choose(core: &AsyncCx, inv: &Invocation, things: &[Thing], at: usize) -> Result<Chosen, CmdError> {
    let thing = &things[at];
    let (map, masked) = core.read(|r| {
        let ed = r.editor();
        Ok::<_, CmdError>((map_of(ed, thing.kind)?, prompt::buffer::in_secret(ed, inv)))
    })??;
    let lit = core.update(|cx| Highlight::show(cx, thing))?;
    let reading = Reading {
        things,
        at,
        view: inv.view,
        masked,
    };
    let chosen = read_chosen(core, inv, map, &reading, &indicator(things, at)).await;
    if let Some(lit) = lit {
        core.update(|cx| lit.hide(cx))?;
    }
    chosen
}

/// Binding arguments take precedence. Otherwise the target fills the first compatible prompt.
async fn run(core: &AsyncCx, inv: &Invocation, thing: Thing, call: CommandCall) -> CmdResult {
    let def = core.read(|r| {
        let ed = r.editor();
        let id = ed.reg.commands.id(&call.name)?;
        let def = ed.reg.commands.get(id)?;
        let on_text = def.flags.contains(CmdFlags::ACTS_ON_TEXT);
        let handler = ed.reg.commands.alias_chain(def).last()?;
        Some((id, Arc::clone(&def.args), on_text, Arc::clone(&handler.name)))
    })?;
    let (id, specs, on_text, handler) =
        def.ok_or_else(|| CmdError::user(format!("No command {}", call.name)))?;
    let given = match &call.args {
        Some(values) => Some(core.read(|r| {
            let commands = &r.editor().reg.commands;
            Args(
                values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| ArgValue::of_value(specs.get(i), v, commands))
                    .collect(),
            )
        })?),
        None => None,
    };
    if call.name.starts_with("prompt.") {
        return run_nested(core, inv, id, inv.origin, given).await;
    }
    let mut at = if thing.candidate_origin.is_some() {
        core.update(|cx| actions::leave_prompt(cx, inv))?
    } else {
        inv.clone()
    };
    if thing.candidate_origin.is_some() && on_text {
        at = core.update(|cx| prompt::launch::placed(cx, &at, id))??;
    }
    let args = match given {
        Some(args) => args,
        None if specs.is_empty() => {
            let value = match (&*call.name, &thing.path) {
                ("compare.files", Some(path)) => ArgValue::Path(path.clone()),
                _ => ArgValue::Text(thing.value()),
            };
            Args(smallvec::smallvec![value])
        }
        None => {
            resolve_injecting(core, &at, &specs, |spec, commands| {
                if matches!(spec, ArgSpec::File { .. } | ArgSpec::VisitFile { .. })
                    && let Some(path) = &thing.path
                {
                    return ArgValue::Path(path.clone());
                }
                ArgValue::of_value(Some(spec), &Value::Str(thing.value()), commands)
            })
            .await?
        }
    };
    actions::acting(&handler, thing, run_nested(core, &at, id, at.origin, Some(args))).await
}

fn act_at_point(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let things = things_of(&core, &inv).await?;
        let mut at = 0;
        loop {
            match choose(&core, &inv, &things, at).await? {
                Chosen::Cycle => at = (at + 1) % things.len(),
                Chosen::Run(call) => return run(&core, &inv, things[at].clone(), call).await,
            }
        }
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "act.at_point",
        "Act on the thing at point or the current candidate: one key of its kind's map runs the action.",
        Handler::Async(act_at_point),
    ))?;
    for (name, doc, parents) in MAPS {
        let parents: SmallVec<[KeymapId; 2]> = parents.iter().map(|p| reg.keymap(p)).collect();
        map::define(reg, name, Some(Arc::from(doc)), Some(&parents))?;
    }
    Ok(())
}
