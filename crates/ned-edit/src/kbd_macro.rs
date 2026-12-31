// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keyboard macro commands. Merge saved definitions by name so other instances'
//! macros and definitions skipped during startup survive a save.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CommandId, ViewId};
use ned_core::AsyncCx;
use ned_core::command::kbd_macro::{
    self as macros, Finished, KbdMacro, MACROS_FILE, NamedMacro, Shortcut, rounds,
};
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation,
    InvokeOrigin, Prefix, SourceSpec,
};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::files::save;
use ned_core::files::visit::abbreviate;
use ned_core::keymap::LookupOpts;
use ned_core::keymap::resolve::{self, Outcome};
use ned_core::lua_syntax::string_literal as lua_string;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::run_each;
use ned_display::{Key, KeyCode, Mods};
use ned_platform::dirs::Dirs;
use ned_platform::fs::Bytes;

use crate::insert::edit_error;
use crate::repeat::repeat_on_final_key;

const NAME_PROMPT: &str = "Name for last kbd macro: ";

fn replayed(inv: &Invocation) -> bool {
    inv.origin == InvokeOrigin::Macro
}

fn start(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    if macros::recording(ed) || macros::executing(ed) {
        let previous = matches!(inv.prefix, Prefix::Universal(_));
        let counter = macros::insert_counter(ed, inv.prefix.numeric(), previous)?.to_string();
        return run_each(cx, inv, |s| s.insert(&counter).map_err(edit_error));
    }
    match inv.prefix {
        Prefix::Universal(n) => {
            let replay_first = n == 1 && macros::defined(ed);
            macros::start(ed, true, None)?;
            if replay_first {
                macros::call(cx, Some(1), replayed(inv), None)?;
            }
            Ok(())
        }
        Prefix::Number(_) | Prefix::Minus => macros::start(ed, false, Some(inv.prefix.numeric())),
        Prefix::None => macros::start(ed, false, None),
    }
}

fn end(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    macros::check_end(cx.editor(), inv)?;
    end_definition(cx, inv)
}

/// Recording counts as the first round, regardless of cursor count.
fn end_definition(cx: &mut Cx<'_>, inv: &Invocation) -> CmdResult {
    if !macros::end(cx, Some(inv))? {
        return Ok(());
    }
    match rounds(inv.prefix) {
        Some(1) => Ok(()),
        rounds => macros::call(cx, rounds.map(|n| n - 1), replayed(inv), None),
    }
}

fn end_or_call(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    macros::check_end(ed, inv)?;
    if macros::recording(ed) {
        return end_definition(cx, inv);
    }
    if matches!(inv.prefix, Prefix::Universal(_)) {
        if let Some(why) = macros::ring_empty(ed) {
            ed.message(why);
            return Ok(());
        }
        let Some(second) = macros::ring_second(ed) else {
            return Ok(());
        };
        return macros::call_macro(cx, &second, Some(1), replayed(inv), None);
    }
    macros::call(cx, rounds(inv.prefix), replayed(inv), None)
}

fn call(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    if macros::recording(cx.editor()) {
        macros::check_end(cx.editor(), inv)?;
        macros::end(cx, Some(inv))?;
    }
    let again = inv.clone();
    let finished: Finished = Box::new(move |cx| repeat_on_final_key(cx, &again, |keys| keys.macro_call));
    macros::call(cx, rounds(inv.prefix), replayed(inv), Some(finished))
}

fn text_arg(args: &Args, i: usize) -> Result<Arc<str>, CmdError> {
    match args.get(i) {
        Some(ArgValue::Text(text)) => Ok(Arc::clone(text)),
        _ => Err(CmdError::user("No text was given")),
    }
}

fn name(cx: &mut Cx<'_>, _inv: &Invocation, args: &Args) -> CmdResult {
    let name = text_arg(args, 0)?;
    let ed = cx.editor();
    macros::name_last(ed, name.trim(), None)?;
    ed.message(format!(
        "Keyboard macro named {}{}",
        macros::NAMED_PREFIX,
        name.trim()
    ));
    Ok(())
}

async fn pick_named(core: &AsyncCx, inv: &Invocation, label: &str) -> Result<NamedMacro, CmdError> {
    let (named, default) = core.read(|r| {
        let ed = r.editor();
        (macros::named(ed), macros::last_name(ed).map(|n| n.name))
    })?;
    if named.is_empty() {
        return Err(CmdError::user("No named keyboard macros"));
    }
    let names: Arc<[Arc<str>]> = named.iter().map(|n| Arc::clone(&n.name)).collect();
    let spec = ArgSpec::Choose {
        prompt: Arc::from(label),
        source: SourceSpec::Static(names),
    };
    let asker = Asker::of(inv);
    let answer = match default {
        Some(default) => prompt::ask_with_default(core, asker, &spec, &default).await?,
        None => prompt::ask(core, asker, &spec, None).await?,
    };
    let chosen = match answer {
        ArgValue::Text(text) => text,
        _ => return Err(CmdError::user("No keyboard macro was chosen")),
    };
    named
        .into_iter()
        .find(|n| *n.name == *chosen)
        .ok_or_else(|| CmdError::user(format!("No keyboard macro named {chosen}")))
}

async fn bind_target(core: &AsyncCx, inv: &Invocation) -> Result<(Arc<str>, Option<CommandId>), CmdError> {
    if matches!(inv.prefix, Prefix::Universal(_)) {
        let named = pick_named(core, inv, "Bind keyboard macro: ").await?;
        return Ok((named.name, Some(named.command)));
    }
    let (defined, named) = core.read(|r| {
        let ed = r.editor();
        (macros::defined(ed), macros::last_name(ed))
    })?;
    if !defined {
        return Err(CmdError::user("No keyboard macro defined"));
    }
    if let Some(named) = named {
        return Ok((named.name, Some(named.command)));
    }
    let spec = ArgSpec::Text {
        prompt: Arc::from(NAME_PROMPT),
        history: None,
        initial: Initial::Empty,
    };
    let name = match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(text) => text,
        _ => return Err(CmdError::user("No name was given")),
    };
    Ok((Arc::from(name.trim()), None))
}

fn bind(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (name, command) = bind_target(&core, &inv).await?;
        let full = core.read(|r| macros::binding_name(r.editor(), &name))??;
        let label = format!("Bind {full} to key: ");
        let typed = match prompt::ask(&core, Asker::of(&inv), &ArgSpec::KeySeq, Some(&label)).await? {
            ArgValue::Keys(keys) => keys,
            _ => return Err(CmdError::user("No key was read")),
        };
        let (keys, reserved) = macro_keys(typed.keys());
        let description = keys.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ");
        let (shortcut, other) = binding_site(&core, inv.view, &keys, &description)?;
        if !reserved && let Some(other) = other {
            let spec = ArgSpec::YesNo {
                prompt: Arc::from(format!("{description} runs command {other}.  Bind anyway?")),
            };
            if prompt::ask(&core, Asker::of(&inv), &spec, None).await? != ArgValue::Bool(true) {
                return Ok(());
            }
        }
        core.update(|cx| {
            let ed = cx.editor();
            if let Some(id) = command {
                macros::bind_named(ed, id, shortcut)?;
            } else {
                macros::name_last(ed, &name, Some(shortcut))?;
            }
            ed.message(format!("Keyboard macro bound to {description}"));
            Ok(())
        })?
    })
}

/// A lone unmodified ASCII digit or uppercase letter gets the reserved prefix without confirmation.
fn macro_keys(typed: &[Key]) -> (Vec<Key>, bool) {
    match typed {
        [key]
            if key.mods().is_empty()
                && matches!(key.code(), KeyCode::Char(c) if c.is_ascii_digit() || c.is_ascii_uppercase()) =>
        {
            let prefix = [
                Key::new(KeyCode::Char('x'), Mods::CTRL),
                Key::new(KeyCode::Char('k'), Mods::CTRL),
            ];
            (prefix.into_iter().chain([*key]).collect(), true)
        }
        _ => (typed.to_vec(), false),
    }
}

fn binding_site(
    core: &AsyncCx,
    view: ViewId,
    keys: &[Key],
    description: &str,
) -> Result<(Shortcut, Option<Arc<str>>), CmdError> {
    let found = core.read(|r| {
        let ed = r.editor();
        let lookup = resolve::lookup(r, core, view, keys, LookupOpts::default());
        let map = lookup.source.and_then(|s| {
            let layer = s.remap.map_or(s.layer, |r| r.layer);
            ed.reg.keymaps.name_of(layer.keymap)
        });
        let map = map.map_or(resolve::GLOBAL_MAP, AsRef::as_ref);
        let other = match lookup.outcome {
            Outcome::Command(id) if macros::named_of(ed, id).is_none() => {
                ed.reg.commands.name_of(id).cloned()
            }
            _ => None,
        };
        (Shortcut::new(map, description), other)
    })?;
    Ok(found)
}

const HEADER: &str = "\
-- Keyboard macros saved by `macro.save`, which writes this file again each time: record and save a
-- macro again to change it, or move its line into init.lua to keep it as your own code. ned runs this
-- file after init.lua.

";

const DEFINE_CALL: &str = "ned.macro.define(";

fn define_line(macro_: &NamedMacro) -> String {
    let mut out = String::from(DEFINE_CALL);
    out.push_str(&lua_string(&macro_.name));
    out.push_str(", ");
    out.push_str(&lua_string(&macro_.keys.describe()));
    match macro_.shortcuts.as_slice() {
        [] => {}
        [key] if &*key.map == resolve::GLOBAL_MAP => {
            out.push_str(&format!(", {{ key = {} }}", lua_string(&key.keys)));
        }
        shortcuts => {
            let pairs = shortcuts
                .iter()
                .map(|key| format!("{{{}, {}}}", lua_string(&key.map), lua_string(&key.keys)))
                .collect::<Vec<_>>();
            out.push_str(&format!(", {{ key = {{{}}} }}", pairs.join(", ")));
        }
    }
    out.push_str(")\n");
    out
}

/// Macro names contain only letters, digits, `_` and `-`, so the closing quote can't be escaped.
fn defined_name(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix(DEFINE_CALL)?.trim_start();
    let rest = rest.strip_prefix('"')?;
    rest.split_once('"').map(|(name, _)| name)
}

/// Only the escapes emitted by [`lua_string`] need to round-trip.
fn read_literal(text: &str) -> Option<(String, &str)> {
    let body = text.strip_prefix('"')?;
    let mut out = Vec::new();
    let mut bytes = body.bytes().enumerate();
    while let Some((at, byte)) = bytes.next() {
        match byte {
            b'"' => return String::from_utf8(out).ok().map(|read| (read, &body[at + 1..])),
            b'\\' => match bytes.next()?.1 {
                b'n' => out.push(b'\n'),
                digit @ b'0'..=b'9' => {
                    let mut value = u32::from(digit - b'0');
                    for _ in 0..2 {
                        let next = bytes.next()?.1;
                        value = value * 10 + u32::from(next.is_ascii_digit().then(|| next - b'0')?);
                    }
                    out.push(u8::try_from(value).ok()?);
                }
                escaped => out.push(escaped),
            },
            byte => out.push(byte),
        }
    }
    None
}

fn file_macro(line: &str) -> Option<Deletable> {
    fn after<'a>(s: &'a str, tokens: &str) -> Option<&'a str> {
        tokens.split_whitespace().try_fold(s.trim_start(), |rest, token| {
            Some(rest.strip_prefix(token)?.trim_start())
        })
    }
    let rest = line.trim_start().strip_prefix(DEFINE_CALL)?;
    let (name, rest) = read_literal(rest.trim_start())?;
    let (keys, rest) = read_literal(after(rest, ",")?)?;
    let mut shortcuts = Vec::new();
    if let Some(value) = after(rest, ", { key =") {
        if let Some(mut pairs) = value.strip_prefix('{') {
            while let Some(pair) = after(pairs, "{") {
                let (map, pair) = read_literal(pair)?;
                let (keys, pair) = read_literal(after(pair, ",")?)?;
                shortcuts.push(Shortcut::new(&map, &keys));
                let rest = after(pair, "}")?;
                pairs = rest.strip_prefix(',').unwrap_or(rest);
            }
            pairs.trim_start().strip_prefix('}')?;
        } else {
            shortcuts.push(Shortcut::global(&read_literal(value)?.0));
        }
    }
    Some(Deletable {
        name: Arc::from(name),
        keys,
        shortcuts,
    })
}

/// Drop later definitions of each replaced name or Lua will load the old keys again.
fn macros_file(existing: &str, named: &[NamedMacro]) -> String {
    let mut out = String::from(HEADER);
    let mut written = vec![false; named.len()];
    let body = existing.strip_prefix(HEADER).unwrap_or(existing);
    for line in body.lines() {
        let slot = defined_name(line).and_then(|name| named.iter().position(|n| *n.name == *name));
        match slot {
            Some(i) if !written[i] => {
                out.push_str(&define_line(&named[i]));
                written[i] = true;
            }
            Some(_) => {}
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    for (macro_, _) in named.iter().zip(&written).filter(|(_, done)| !**done) {
        out.push_str(&define_line(macro_));
    }
    out
}

fn without_macro(existing: &str, name: &str) -> Option<String> {
    let mut out = String::from(HEADER);
    let mut found = false;
    let body = existing.strip_prefix(HEADER).unwrap_or(existing);
    for line in body.lines() {
        if defined_name(line) == Some(name) {
            found = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    found.then_some(out)
}

fn macro_paths(ed: &Editor) -> Option<(PathBuf, PathBuf)> {
    let dirs = ed.ext.get::<Dirs>()?;
    Some((dirs.config().join(MACROS_FILE), dirs.state().to_owned()))
}

fn macro_text<'a>(path: &Path, bytes: &'a [u8]) -> Result<&'a str, CmdError> {
    std::str::from_utf8(bytes)
        .map_err(|err| CmdError::user(format!("Cannot read {}: {err}", abbreviate(path))))
}

async fn read_macros(core: &AsyncCx, path: &Path) -> Result<String, CmdError> {
    let vfs = core.services().vfs.clone();
    match vfs.read(path).await {
        Ok(bytes) => macro_text(path, &bytes).map(str::to_owned),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(CmdError::user(format!("Cannot read {}: {err}", abbreviate(path)))),
    }
}

/// Read under the same lock that the caller keeps until the write completes.
async fn locked_macros<'a>(
    core: &AsyncCx,
    inv: &Invocation,
    path: &'a Path,
    state: PathBuf,
) -> Result<(impl Send + use<>, save::FileEdit<'a>), CmdError> {
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(
        core,
        "macros",
        "Opening macros.lua for writing".to_owned(),
    )?;
    activity
        .wait(inv, async {
            if let Some(parent) = path.parent() {
                core.services()
                    .vfs
                    .create_dir_all(parent)
                    .await
                    .map_err(|e| CmdError::user(format!("Cannot write {}: {e}", abbreviate(path))))?;
            }
            let target = path.to_owned();
            let lock = core
                .services()
                .cpu
                .run(ned_base::Prio::Io, inv.cancel.clone(), move |_| {
                    ned_store::config::lock_macros(&target, &state).map_err(|e| CmdError::user(e.to_string()))
                })
                .await??;
            Ok((lock, save::FileEdit::read(core, path).await?))
        })
        .await?
}

fn to_save(ed: &Editor) -> Result<Vec<NamedMacro>, CmdError> {
    let named = macros::for_save(ed);
    if named.is_empty() {
        let hint = if macros::defined(ed) {
            "Name the last keyboard macro first (\\[macro.name])"
        } else {
            "No named keyboard macros to save"
        };
        return Err(CmdError::user(hint));
    }
    Ok(named)
}

fn changed_on_disk(name: &str) -> CmdError {
    CmdError::user(format!("Keyboard macro {name} changed on disk"))
}

/// Check each local change against the last definition read or written here.
/// A different instance can have changed or deleted it while we waited for the lock.
fn changes_to_save(named: &[NamedMacro], existing: &str) -> Result<(Vec<NamedMacro>, usize), CmdError> {
    let mut changes = Vec::new();
    let mut count = 0;
    for n in named {
        let line = existing
            .lines()
            .rev()
            .find(|line| defined_name(line) == Some(n.name.as_ref()));
        if n.baseline
            .as_ref()
            .is_some_and(|(keys, shortcuts)| *keys == n.keys && *shortcuts == n.shortcuts)
        {
            count += usize::from(line.is_some());
            continue;
        }
        let disk = line.and_then(file_macro);
        let matches = |keys: &KbdMacro, shortcuts: &[Shortcut]| {
            disk.as_ref()
                .is_some_and(|d| d.keys == keys.describe() && d.shortcuts == shortcuts)
        };
        let unchanged = match &n.baseline {
            Some((keys, key)) => matches(keys, key),
            None => line.is_none(),
        };
        if !unchanged && !matches(&n.keys, &n.shortcuts) {
            return Err(changed_on_disk(&n.name));
        }
        changes.push(n.clone());
        count += 1;
    }
    if count == 0 {
        return Err(CmdError::user("No named keyboard macros to save"));
    }
    Ok((changes, count))
}

fn save(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (named, paths) = core.read(|r| {
            let ed = r.editor();
            to_save(ed).map(|named| (named, macro_paths(ed)))
        })??;
        let (path, state) =
            paths.ok_or_else(|| CmdError::user("This editor has no configuration directory"))?;
        let (_lock, file) = locked_macros(&core, &inv, &path, state).await?;
        let (changes, count) = file
            .apply(&core, |bytes| {
                let existing = macro_text(&path, bytes)?;
                let (changes, count) = changes_to_save(&named, existing)?;
                let text = (!changes.is_empty()).then(|| Bytes::from(macros_file(existing, &changes)));
                Ok((text, (changes, count)))
            })
            .await?;
        core.update(|cx| {
            let ed = cx.editor();
            macros::mark_saved(ed, &changes);
            let noun = if count == 1 { "macro" } else { "macros" };
            ed.message(format!("Saved {count} keyboard {noun} in {}", abbreviate(&path)));
        })?;
        Ok(())
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Deletable {
    name: Arc<str>,
    keys: String,
    shortcuts: Vec<Shortcut>,
}

impl Deletable {
    /// A local edit may differ from the saved definition it was based on.
    fn check_disk(&self, original: Option<&NamedMacro>, existing: &str) -> CmdResult {
        let expected = match original {
            Some(named) => named.baseline.as_ref().map(|(keys, shortcuts)| Deletable {
                name: Arc::clone(&self.name),
                keys: keys.describe(),
                shortcuts: shortcuts.clone(),
            }),
            None => Some(self.clone()),
        };
        let mut found = false;
        for line in existing
            .lines()
            .filter(|line| defined_name(line) == Some(&*self.name))
        {
            found = true;
            if expected.is_none() || file_macro(line) != expected {
                return Err(changed_on_disk(&self.name));
            }
        }
        if !found && expected.is_some() {
            return Err(changed_on_disk(&self.name));
        }
        Ok(())
    }

    fn bindings(&self) -> Option<String> {
        let keys: Vec<_> = self.shortcuts.iter().map(|k| k.keys.as_ref()).collect();
        (!keys.is_empty()).then(|| keys.join(", "))
    }

    fn choice(&self) -> Choice {
        let keys = Field::doc(self.keys.as_str());
        match self.bindings() {
            Some(key) => Choice::new(Arc::clone(&self.name), [keys, Field::key(key)]),
            None => Choice::new(Arc::clone(&self.name), [keys]),
        }
    }
}

/// Exclude macros defined in user code because that code would recreate them.
fn deletable(named: &[NamedMacro], file: &str) -> Vec<Deletable> {
    let mut offered: Vec<Deletable> = named
        .iter()
        .filter(|n| !n.from_code)
        .map(|n| Deletable {
            name: Arc::clone(&n.name),
            keys: n.keys.describe(),
            shortcuts: n.shortcuts.clone(),
        })
        .collect();
    for line in file.lines() {
        if let Some(saved) = file_macro(line)
            && !named.iter().any(|n| n.name == saved.name)
            && !offered.iter().any(|d| d.name == saved.name)
        {
            offered.push(saved);
        }
    }
    offered.sort_by(|a, b| a.name.cmp(&b.name));
    offered
}

/// Reread under lock after the picker closes to preserve concurrent saves.
fn delete(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (named, paths) = core.read(|r| {
            let ed = r.editor();
            (macros::named(ed), macro_paths(ed))
        })?;
        let file = match &paths {
            Some((path, _)) => read_macros(&core, path).await?,
            None => String::new(),
        };
        let offered = deletable(&named, &file);
        if offered.is_empty() {
            return Err(CmdError::user("No named macros"));
        }
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Delete keyboard macro: "),
            source: SourceSpec::Annotated(offered.iter().map(Deletable::choice).collect()),
        };
        let chosen = match prompt::ask(&core, Asker::of(&inv), &spec, None).await? {
            ArgValue::Text(text) => text,
            _ => return Err(CmdError::user("No keyboard macro was chosen")),
        };
        let chosen = offered
            .into_iter()
            .find(|d| *d.name == *chosen)
            .ok_or_else(|| CmdError::user(format!("No keyboard macro named {chosen}")))?;
        let original = named.iter().find(|n| n.name == chosen.name);
        let command = macros::command_name(&chosen.name)?;
        let unchanged = |ed: &Editor| {
            ed.reg
                .commands
                .id(&command)
                .and_then(|id| macros::named_of(ed, id))
                .as_ref()
                == original
        };
        if let Some((path, state)) = paths {
            let (_lock, file) = locked_macros(&core, &inv, &path, state).await?;
            file.apply(&core, |bytes| {
                if !core.read(|r| unchanged(r.editor()))? {
                    return Ok((None, ()));
                }
                let existing = macro_text(&path, bytes)?;
                chosen.check_disk(original, existing)?;
                Ok((without_macro(existing, &chosen.name).map(Bytes::from), ()))
            })
            .await?;
        }
        core.update(|cx| {
            let ed = cx.editor();
            if !unchanged(ed) {
                return;
            }
            macros::delete(ed, &chosen.name);
            ed.message(match chosen.bindings() {
                Some(key) => format!("Deleted macro {} ({key})", chosen.name),
                None => format!("Deleted macro {}", chosen.name),
            });
        })?;
        Ok(())
    })
}

fn edit(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let named = if matches!(inv.prefix, Prefix::Universal(_)) {
            Some(pick_named(&core, &inv, "Edit keyboard macro: ").await?)
        } else {
            None
        };
        let keys = match &named {
            Some(named) => named.keys.clone(),
            None => core
                .read(|r| macros::last(r.editor()))?
                .ok_or_else(|| CmdError::user("No keyboard macro defined"))?,
        };
        let spec = ArgSpec::Text {
            prompt: Arc::from("Keys: "),
            history: None,
            initial: Initial::Text(Arc::from(keys.describe())),
        };
        let edited = match prompt::ask(&core, Asker::of(&inv), &spec, None).await? {
            ArgValue::Text(text) => text,
            _ => return Err(CmdError::user("No keys were given")),
        };
        let keys = KbdMacro::parse(&edited).map_err(|err| CmdError::user(format!("Bad keys: {err}")))?;
        if keys.is_empty() {
            return Err(CmdError::user("A keyboard macro needs keys"));
        }
        core.update(|cx| {
            let ed = cx.editor();
            match &named {
                Some(named) => macros::name_macro(ed, &named.name, &keys).map(drop)?,
                None => macros::set_last(ed, keys)?,
            }
            ed.message("Keyboard macro edited");
            Ok(())
        })?
    })
}

const DISPLAY_WIDTH: usize = 60;

/// The counter belongs to all macros, so omit it from individual descriptions.
fn display(keys: &KbdMacro) -> String {
    let described = keys.describe();
    let cut = (described.chars().count() > DISPLAY_WIDTH)
        .then(|| described.char_indices().nth(DISPLAY_WIDTH - 1))
        .flatten();
    match cut {
        Some((at, _)) => format!("Macro: {}...", &described[..at]),
        None => format!("Macro: {described}"),
    }
}

fn cycle(cx: &mut Cx<'_>, next: bool) -> CmdResult {
    let ed = cx.editor();
    if let Some(why) = macros::ring_empty(ed) {
        ed.message(why);
        return Ok(());
    }
    let keys = macros::cycle_ring(ed, next)?;
    ed.message(display(&keys));
    Ok(())
}

fn ring_next(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    cycle(cx, true)
}

fn ring_previous(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    cycle(cx, false)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "macro.start",
            "Start defining a keyboard macro (N: set its counter; \\[prefix.universal]: append to the last); while defining, \
             insert its counter.\n\n\
             Recording skips ned's password prompts. On Linux and macOS it also skips keys in \
             a local terminal while line input is on and echo is off. Replay stops there.\n\n\
             Stop recording before typing a password in a Windows terminal or when a remote \
             program asks for one over SSH. ned cannot detect those prompts.",
            Handler::Sync(start),
        )
        .on_text(),
    )?;
    let commands: [crate::SyncCommand; 5] = [
        (
            "macro.end",
            "End the keyboard macro being defined; with a count N, then call it N - 1 times.",
            end,
        ),
        (
            "macro.end_or_call",
            "End the keyboard macro being defined, else call the last one N times (0: until it fails).\n\n\
             Outside a recording, a bare \\[prefix.universal] calls the previous macro in the ring once.",
            end_or_call,
        ),
        (
            "macro.call",
            "End the keyboard macro being defined, then call the last one N times; the final key of `\\[macro.call]` calls it again.",
            call,
        ),
        (
            "macro.ring_next",
            "Make the oldest keyboard macro of the ring the last one, the last going to the ring's head.",
            ring_next,
        ),
        (
            "macro.ring_previous",
            "Make the newest older keyboard macro of the ring the last one, the last going to its end.",
            ring_previous,
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Sync(handler)))?;
    }
    let naming = ArgSpec::Text {
        prompt: Arc::from(NAME_PROMPT),
        history: None,
        initial: Initial::Empty,
    };
    reg.command(
        CommandDef::anywhere(
            "macro.name",
            "Name the last keyboard macro: it becomes the command macro.NAME.",
            Handler::Sync(name),
        )
        .with_args(vec![naming]),
    )?;
    let commands: [crate::AsyncCommand; 4] = [
        (
            "macro.bind",
            "Bind the last keyboard macro (named first if needed), or with \\[prefix.universal] a named one, to a key.",
            bind,
        ),
        (
            "macro.save",
            "Save the named keyboard macros in macros.lua of the configuration directory.",
            save,
        ),
        (
            "macro.delete",
            "Delete a named keyboard macro: its command, its key and its line in macros.lua.",
            delete,
        ),
        (
            "macro.edit",
            "Edit the last keyboard macro's keys, or with \\[prefix.universal] a named macro's.",
            edit,
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(handler)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn macro_(name: &str, keys: &str) -> NamedMacro {
        NamedMacro {
            name: Arc::from(name),
            command: CommandId(0),
            keys: KbdMacro::parse(keys).unwrap(),
            shortcuts: Vec::new(),
            from_code: false,
            baseline: None,
            unit: ned_base::UnitId::default(),
        }
    }

    #[test]
    fn a_save_keeps_the_files_other_macros_and_replaces_its_own_in_place() {
        let existing = format!(
            "{HEADER}ned.macro.define(\"keep\", \"C-e !\")\n-- mine\nned.macro.define(\"tag\", \"x\")\n\
             ned.macro.define(\"tag\", \"y\")\n"
        );
        let text = macros_file(&existing, &[macro_("tag", "C-a z"), macro_("new", "M-f")]);
        assert_eq!(
            text,
            format!(
                "{HEADER}ned.macro.define(\"keep\", \"C-e !\")\n-- mine\nned.macro.define(\"tag\", \"C-a z\")\n\
                 ned.macro.define(\"new\", \"M-f\")\n"
            )
        );
        assert_eq!(
            macros_file("", &[macro_("new", "M-f")]),
            format!("{HEADER}ned.macro.define(\"new\", \"M-f\")\n")
        );
    }

    fn macro_editor() -> Editor {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let unit = ed.units.open("macros");
        ned_core::install(&mut Registrar::new(
            &mut ed,
            unit,
            ned_core::registry::OwnerClass::Base,
        ))
        .unwrap();
        ed
    }

    #[test]
    fn only_the_effective_macro_binding_is_saved() {
        let mut ed = macro_editor();
        let key = "C-x C-k 1";
        for (name, text) in [("zeta", "x"), ("alpha", "y")] {
            let id = macros::name_macro(&mut ed, name, &KbdMacro::parse(text).unwrap()).unwrap();
            macros::bind_named(&mut ed, id, Shortcut::global(key)).unwrap();
        }
        let named = to_save(&ed).unwrap();
        assert_eq!(named[0].shortcuts, [Shortcut::global(key)]);
        assert!(named[1].shortcuts.is_empty());
        let disk = macros_file("", &named);
        macros::mark_saved(&ed, &named);
        let (changes, _) = changes_to_save(&to_save(&ed).unwrap(), &disk).unwrap();
        assert!(changes.is_empty());
    }

    #[test]
    fn a_runtime_override_does_not_erase_the_saved_key() {
        use ned_core::keymap::map::{self, Binding};
        use ned_core::registry::OwnerClass;

        let mut ed = macro_editor();
        let key = "<f5>";
        let id = macros::name_macro(&mut ed, "first", &KbdMacro::parse("x").unwrap()).unwrap();
        macros::bind_named(&mut ed, id, Shortcut::global(key)).unwrap();
        let first = to_save(&ed).unwrap();
        let disk = macros_file("", &first);
        macros::mark_saved(&ed, &first);
        let unit = ed.units.open("override");
        map::bind(
            &mut Registrar::new(&mut ed, unit, OwnerClass::User),
            "global",
            key,
            Binding::command(macros::DISCARD),
        )
        .unwrap();
        macros::name_macro(&mut ed, "other", &KbdMacro::parse("y").unwrap()).unwrap();
        let (changes, _) = changes_to_save(&to_save(&ed).unwrap(), &disk).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(&*changes[0].name, "other");
        assert!(macros_file(&disk, &changes).contains(&define_line(&first[0])));
    }

    #[test]
    fn a_save_acknowledges_only_the_names_keys_and_bindings_written() {
        let mut ed = macro_editor();
        let keys = KbdMacro::parse("a").unwrap();
        let first = macros::name_macro(&mut ed, "first", &keys).unwrap();
        macros::name_macro(&mut ed, "edited", &keys).unwrap();
        macros::name_macro(&mut ed, "kept", &keys).unwrap();
        let snapshot = to_save(&ed).unwrap();
        let disk = macros_file("", &snapshot);
        macros::name_macro(&mut ed, "later", &keys).unwrap();
        macros::name_macro(&mut ed, "edited", &KbdMacro::parse("b").unwrap()).unwrap();
        macros::bind_named(&mut ed, first, Shortcut::global("<f5>")).unwrap();
        macros::mark_saved(&ed, &snapshot);
        let (changes, _) = changes_to_save(&to_save(&ed).unwrap(), &disk).unwrap();
        let names: Vec<_> = changes.iter().map(|n| &*n.name).collect();
        assert_eq!(names, ["edited", "first", "later"]);
        let disk = macros_file(&disk, &changes);
        assert!(disk.contains(r#"define("later", "a")"#));
        assert!(disk.contains(r#"define("edited", "b")"#));
        assert!(disk.contains(r#"define("first", "a", { key = "<f5>" })"#));
    }

    #[test]
    fn deletion_checks_the_saved_keys_and_binding_even_for_a_locally_edited_macro() {
        let mut saved = macro_("tag", "a");
        saved.shortcuts.push(Shortcut::global("<f6>"));
        let disk = define_line(&saved);
        let mut edited = macro_("tag", "b");
        edited.baseline = Some((saved.keys.clone(), saved.shortcuts.clone()));
        let row = deletable(std::slice::from_ref(&edited), &disk).remove(0);
        assert!(row.check_disk(Some(&edited), &disk).is_ok());
        let rebound = disk.replace("<f6>", "<f7>");
        assert!(row.check_disk(Some(&edited), &rebound).is_err());
        let unloaded = file_macro(&disk).unwrap();
        assert!(unloaded.check_disk(None, &rebound).is_err());
        assert!(unloaded.check_disk(None, &disk).is_ok());
    }

    #[test]
    fn a_delete_drops_the_names_lines_and_keeps_the_others() {
        let existing = format!(
            "{HEADER}ned.macro.define(\"keep\", \"C-e !\")\n-- mine\nned.macro.define(\"tag\", \"x\")\n\
             ned.macro.define(\"tag\", \"y\")\n"
        );
        assert_eq!(
            without_macro(&existing, "tag"),
            Some(format!(
                "{HEADER}ned.macro.define(\"keep\", \"C-e !\")\n-- mine\n"
            ))
        );
        let alone = format!("{HEADER}ned.macro.define(\"tag\", \"x\")\n");
        assert_eq!(
            without_macro(&alone, "tag").as_deref(),
            Some(HEADER),
            "the header stays"
        );
        assert_eq!(without_macro(&existing, "other"), None, "no line, no write");
    }

    #[test]
    fn a_line_of_macros_lua_reads_back_as_it_was_written() {
        let mut saved = macro_("tag", "C-a \" \\ SPC <text:61,3000,62>");
        saved.shortcuts.push(Shortcut::global("C-x C-k 1"));
        let read = file_macro(&define_line(&saved));
        let expected = Deletable {
            name: Arc::from("tag"),
            keys: saved.keys.describe(),
            shortcuts: saved.shortcuts.clone(),
        };
        assert_eq!(read, Some(expected));
        saved.shortcuts.push(Shortcut::new("normal", "x"));
        assert_eq!(
            file_macro(&define_line(&saved)).unwrap().shortcuts,
            saved.shortcuts
        );
        assert_eq!(
            read_literal("\"a\\010b\\\"\" rest"),
            Some(("a\nb\"".to_owned(), " rest"))
        );
        assert_eq!(read_literal("\"open"), None);
        assert_eq!(file_macro("-- ned.macro.define(\"x\", \"a\")"), None);
    }
}
