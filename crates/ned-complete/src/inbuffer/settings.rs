// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Completion of the options in the user's configuration files without a language server.

use std::collections::BTreeSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, Pos};
use ned_core::keymap::describe::KeyNames;
use ned_core::lua_syntax::{is_identifier, string_literal};
use ned_core::option::def::{OptionDef, default_of, live};
use ned_core::option::literal::{lua_value, toml_key, toml_string, toml_value};
use ned_core::option::{OptType, ScopeMask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{CmdError, Cx, Editor};
use ned_platform::dirs::Dirs;
use ned_store::config::LUA_FILES;
use ned_store::settings_toml::{option_group, option_key};
use ned_text::Text;

use super::{CompletionProvider, CompletionRequest, define_provider};
use crate::source::{Candidate, CandidateBatch, CandidateSink, deliver};

/// Prefer registered options to buffer words (100), but let paths (200) win.
pub const SETTINGS_PRIORITY: i32 = 150;

const TOML_FILE: &str = "settings.toml";

/// How far to look back for a table header and ahead for keys, in lines.
const MAX_LINES: u32 = 10_000;

const LUA_OPT: &str = "ned.opt.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum File {
    Toml,
    Lua,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Site {
    Table(Option<char>),
    Key {
        table: Option<String>,
        quote: Option<char>,
    },
    Value {
        name: String,
        file: File,
        quote: Option<char>,
    },
    Group,
    LuaKey {
        group: String,
    },
    Name {
        quote: char,
        lists_only: bool,
    },
}

struct Settings;

impl CompletionProvider for Settings {
    fn name(&self) -> &str {
        "settings"
    }

    fn applies(&self, ed: &Editor, buffer: BufferId) -> bool {
        file_of(ed, buffer).is_some()
    }

    fn bounds(&self, ed: &Editor, buffer: BufferId, pos: Pos) -> Option<Range<Pos>> {
        site_at(ed, buffer, pos).map(|(_, start, _)| start..pos)
    }

    fn secondary_bounds(&self, ed: &Editor, req: &CompletionRequest, pos: Pos) -> Option<Range<Pos>> {
        let (site, start, _) = site_at(ed, req.buffer, pos)?;
        // As at the secondary cursor, stop before temporary M-SPC filters.
        let (primary, _, _) = site_at(ed, req.buffer, req.pos.checked_sub(req.filter_len)?)?;
        (site == primary).then_some(start..pos)
    }

    fn suffix(&self, typed: &str, after: &str, value: &str, partial: bool) -> Option<usize> {
        // Just before an opening quote, the candidate is a whole literal.
        // Inside a string both delimiters stay in the buffer.
        if value.starts_with('"') && after.starts_with(['"', '\'']) {
            return after.starts_with(value).then_some(value.len());
        }

        // The dot after a Lua group belongs to the next field. A full
        // option name or a dotted TOML key can include the dot itself.
        let dotted = value.contains('.');
        let end = after
            .find(|c| !(is_key_char(c) || c.is_alphanumeric() || dotted && c == '.'))
            .unwrap_or(after.len());
        super::insert::reuse(typed, &after[..end], value, partial)
    }

    fn complete(&self, cx: &mut Cx<'_>, req: CompletionRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let ed = cx.editor();
        let (site, _, line) =
            site_at(ed, req.buffer, req.pos).ok_or_else(|| CmdError::user("No setting here"))?;
        let set = match (&site, ed.buffers.get(req.buffer)) {
            (Site::Key { .. }, Some(b)) => keys_set(b.text(), line),
            _ => BTreeSet::new(),
        };
        let candidates = candidates(ed, &site, &set);
        deliver(cx, sink, CandidateBatch(candidates));
        Ok(())
    }
}

fn file_of(ed: &Editor, buffer: BufferId) -> Option<File> {
    let dir = ed.ext.get::<Dirs>()?.config();
    let file = ed.buffers.get(buffer)?.file.as_ref()?;
    let is = |name: &str| {
        let path = dir.join(name);
        file.path == path || file.canonical.as_deref() == Some(path.as_path())
    };
    if is(TOML_FILE) {
        Some(File::Toml)
    } else {
        LUA_FILES.iter().any(|name| is(name)).then_some(File::Lua)
    }
}

fn site_at(ed: &Editor, buffer: BufferId, pos: Pos) -> Option<(Site, Pos, u32)> {
    let file = file_of(ed, buffer)?;
    let text = ed.buffers.get(buffer)?.text();
    let pos = pos.min(text.len());
    let line = text.line_of(pos);
    let start = text.line_range(line).start;
    let before = text.slice(start..pos).to_cow();
    let (site, at) = match file {
        File::Toml => toml_site(text, line, &before)?,
        File::Lua => lua_site(&before)?,
    };
    Some((site, start + at, line))
}

/// Inside a string, match its contents. Both quote delimiters belong to the buffer.
fn value_site(name: String, file: File, before: &str, value: &str) -> Option<(Site, usize)> {
    let (value, quote) = string_prefix(value, file)?;
    Some((Site::Value { name, file, quote }, before.len() - value.len()))
}

fn string_prefix(part: &str, file: File) -> Option<(&str, Option<char>)> {
    let part = part.trim_start();
    let Some(delimiter @ ('"' | '\'')) = part.chars().next() else {
        return Some((part, None));
    };

    let escapes = file == File::Lua || delimiter == '"';
    let mut chars = part[1..].chars();
    while let Some(c) = chars.next() {
        if c == delimiter {
            return None;
        }
        if escapes && c == '\\' {
            chars.next();
        }
    }
    Some((&part[1..], Some(delimiter)))
}

fn toml_site(text: &Text, line: u32, before: &str) -> Option<(Site, usize)> {
    let trimmed = before.trim_start();
    if let Some(header) = trimmed.strip_prefix('[') {
        if header.starts_with('[') || header.contains(']') {
            return None;
        }
        let (name, quote) = toml_prefix(header)?;
        return Some((Site::Table(quote), before.len() - name.len()));
    }
    let (_, table) = header_above(text, line)?;
    if let Some((key, value)) = trimmed.split_once('=') {
        let key = option_key(key)?;
        let name = match table {
            Some(table) => format!("{table}.{key}"),
            None => key,
        };
        return value_site(name, File::Toml, before, value);
    }
    // At the root, ui."line_n" keeps the group outside the completed
    // string. In "ui.line_n" the whole name belongs inside the quotes.
    let (table, key) = match trimmed.split_once('.') {
        Some((group, key)) if table.is_none() && key.trim_start().starts_with(['"', '\'']) => {
            (Some(option_key(group)?), key)
        }
        _ => (table, trimmed),
    };
    let (key, quote) = toml_prefix(key)?;
    if table.is_some() && quote.is_none() && key.contains('.') {
        return None;
    }

    Some((Site::Key { table, quote }, before.len() - key.len()))
}

fn toml_prefix(part: &str) -> Option<(&str, Option<char>)> {
    let (name, quote) = string_prefix(part, File::Toml)?;
    (quote.is_some() || is_name(name)).then_some((name, quote))
}

/// The first key line and its enclosing group, or no group at top level.
/// Stop at an unsupported header rather than using a previous group.
fn header_above(text: &Text, line: u32) -> Option<(u32, Option<String>)> {
    for l in (line.saturating_sub(MAX_LINES)..line).rev() {
        let content = text.slice(text.line_range(l)).to_cow();
        if content.trim_start().starts_with('[') {
            return Some((l + 1, Some(option_group(&content)?)));
        }
    }
    (line <= MAX_LINES).then_some((0, None))
}

/// Only the group separator is a TOML table boundary.
fn written_key(key: &str, top: bool) -> String {
    if top && let Some((group, rest)) = key.split_once('.') {
        return format!("{}.{}", toml_key(group), toml_key(rest));
    }
    toml_key(key)
}

/// Skip the current line so the key being edited remains a candidate.
fn keys_set(text: &Text, line: u32) -> BTreeSet<String> {
    let Some((first, table)) = header_above(text, line) else {
        return BTreeSet::new();
    };
    let last = text.line_count().max(1).min(line.saturating_add(MAX_LINES));
    let mut set = BTreeSet::new();
    for l in (first..last).filter(|l| *l != line) {
        let content = text.slice(text.line_range(l)).to_cow();
        if l > line && content.trim_start().starts_with('[') {
            break;
        }
        if let Some(key) = content.split_once('=').and_then(|(key, _)| option_key(key)) {
            set.insert(match &table {
                Some(group) => format!("{group}.{key}"),
                None => key,
            });
        }
    }
    set
}

fn lua_site(before: &str) -> Option<(Site, usize)> {
    if let Some(site) = lua_named(before) {
        return Some(site);
    }
    if let Some(site) = lua_set_value(before) {
        return Some(site);
    }

    let path_start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
        .last()
        .map_or(before.len(), |(i, _)| i);
    if let Some(rest) = before[path_start..].strip_prefix(LUA_OPT) {
        let after_opt = path_start + LUA_OPT.len();
        return Some(match rest.split_once('.') {
            Some((group, _)) => {
                let site = Site::LuaKey {
                    group: group.to_owned(),
                };
                (site, after_opt + group.len() + 1)
            }
            None => (Site::Group, after_opt),
        });
    }
    let (target, value) = before.rsplit_once('=')?;
    let name = target
        .trim_end()
        .rsplit(|c: char| c.is_whitespace() || c == '(' || c == ',')
        .next()?
        .strip_prefix(LUA_OPT)?;
    if name.is_empty() || value.contains([',', ')']) {
        return None;
    }
    value_site(name.to_owned(), File::Lua, before, value)
}

fn lua_named(before: &str) -> Option<(Site, usize)> {
    let (at, quote) = before.char_indices().rfind(|(_, c)| matches!(c, '"' | '\''))?;
    let before = before[..at].trim_end();
    let lists_only = match lua_function(before.strip_suffix('(').unwrap_or(before))? {
        "ned.option.get" | "ned.option.info" | "ned.option.reset" | "ned.option.set" | "ned.option.watch" => {
            false
        }
        "ned.opt.append" | "ned.opt.remove" => true,
        _ => return None,
    };
    Some((Site::Name { quote, lists_only }, at + 1))
}

/// Only the second argument of a direct call with a literal option name.
fn lua_set_value(before: &str) -> Option<(Site, usize)> {
    let (args, value) = before.rsplit_once(',')?;
    let (call, name) = args.rsplit_once('(')?;
    if lua_function(call)? != "ned.option.set" {
        return None;
    }

    let name = name.trim();
    let quote = name.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let name = name[1..].strip_suffix(quote)?;
    let value = value.trim_start();
    if name.is_empty() || !is_name(name) || !(value.starts_with(['"', '\'']) || is_name(value)) {
        return None;
    }

    value_site(name.to_owned(), File::Lua, before, value)
}

fn lua_function(call: &str) -> Option<&str> {
    call.trim_end()
        .rsplit(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.'))
        .next()
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_name(s: &str) -> bool {
    s.chars().all(|c| is_key_char(c) || c == '.')
}

/// TOML and `ned.opt.x =` set global values.
fn options<'a>(ed: &'a Editor, site: &Site) -> Vec<&'a OptionDef> {
    let global = matches!(site, Site::Table(_) | Site::Key { .. } | Site::Value { .. });
    let mut defs: Vec<&OptionDef> = ed
        .reg
        .options
        .iter()
        .filter_map(|(id, _)| live(ed, id))
        .filter(|def| !global || def.scopes.contains(ScopeMask::GLOBAL))
        .collect();
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    defs.dedup_by(|a, b| a.name == b.name);
    defs
}

fn candidates(ed: &Editor, site: &Site, set: &BTreeSet<String>) -> Vec<Candidate> {
    let defs = options(ed, site);
    let keys = &mut KeyNames::here(ed);
    match site {
        Site::Table(_) | Site::Group => {
            let groups: BTreeSet<&str> = defs
                .iter()
                .filter_map(|d| d.name.split_once('.'))
                .map(|(group, _)| group)
                .collect();
            groups
                .into_iter()
                .filter_map(|group| {
                    let written = match site {
                        Site::Table(Some(delimiter)) => contents(group, File::Toml, *delimiter)?,
                        Site::Table(None) => toml_key(group),
                        _ if is_identifier(group) => group.to_owned(),
                        _ => return None,
                    };
                    Some(Candidate::new(written))
                })
                .collect()
        }
        Site::Key { table, quote } => defs
            .iter()
            .filter(|d| !set.contains(&*d.name))
            .filter_map(|d| {
                let key = match (table, d.name.split_once('.')) {
                    (Some(table), Some((group, key))) if group == table => key,
                    (None, _) => &*d.name,
                    _ => return None,
                };
                let written = if let Some(delimiter) = quote {
                    contents(key, File::Toml, *delimiter)?
                } else {
                    written_key(key, table.is_none())
                };
                Some(described(keys, d, written, File::Toml))
            })
            .collect(),
        Site::LuaKey { group } => defs
            .iter()
            .filter_map(|d| {
                let (g, key) = d.name.split_once('.')?;
                (g == group && key.split('.').all(is_identifier))
                    .then(|| described(keys, d, key.to_owned(), File::Lua))
            })
            .collect(),
        Site::Name { quote, lists_only } => defs
            .iter()
            .filter(|d| !lists_only || d.ty.list_item().is_some())
            .filter_map(|d| {
                let written = contents(&d.name, File::Lua, *quote)?;
                Some(described(keys, d, written, File::Lua))
            })
            .collect(),
        Site::Value { name, file, quote } => defs
            .iter()
            .find(|d| *d.name == **name)
            .map(|d| {
                values(ed, d, *file, *quote)
                    .into_iter()
                    .map(Candidate::new)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn described(keys: &mut KeyNames<'_>, def: &OptionDef, text: String, file: File) -> Candidate {
    let summary = ned_core::help::keyed_summary(keys, &def.doc);
    let annotation = match literal(&default_of(def), file) {
        Some(default) => format!("{summary} (default {default})"),
        None => summary,
    };
    Candidate::new(text).with_annotation(annotation)
}

/// Escape for the delimiters already in the buffer. A single-quoted
/// TOML string has no escape for an apostrophe.
fn contents(s: &str, file: File, delimiter: char) -> Option<String> {
    if file == File::Toml && delimiter == '\'' {
        return (!s.contains(['\'', '\n', '\r'])).then(|| s.to_owned());
    }
    let mut text = match file {
        File::Lua => string_literal(s),
        File::Toml => toml_string(s),
    };
    text.pop();
    text.remove(0);
    if delimiter == '\'' {
        text = text.replace('\'', "\\'");
    }
    Some(text)
}

fn values(ed: &Editor, def: &OptionDef, file: File, quote: Option<char>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |v: Value| {
        let text = match (quote, &v) {
            (None, _) => literal(&v, file),
            (Some(delimiter), Value::Str(s)) => contents(s, file, delimiter),
            _ => None,
        };
        if let Some(text) = text
            && !out.contains(&text)
        {
            out.push(text);
        }
    };
    type_values(&def.selectable_type(), &mut add);
    add(default_of(def));
    if let Some(example) = ned_core::option::store::example(ed, def.id) {
        add(example.clone());
    }
    out
}

fn type_values(ty: &OptType, add: &mut impl FnMut(Value)) {
    match ty {
        OptType::Bool => {
            add(Value::Bool(true));
            add(Value::Bool(false));
        }
        OptType::Enum(names) => {
            for name in names.iter() {
                add(Value::Str(Arc::clone(name)));
            }
        }
        OptType::Auto(inner) => {
            add(Value::Str(Arc::from("auto")));
            type_values(inner, add);
        }
        OptType::Optional(inner) => type_values(inner, add),
        OptType::OrFalse(inner) => {
            add(Value::Bool(false));
            type_values(inner, add);
        }
        _ => {}
    }
}

fn literal(v: &Value, file: File) -> Option<String> {
    // A map is entered key by key. Handles and script functions have no completion literal.
    fn offered(value: &Value) -> bool {
        match value {
            Value::List(items) => items.iter().all(offered),
            Value::Map(_) | Value::Handle(_) | Value::Script(_) => false,
            _ => true,
        }
    }
    if !offered(v) {
        return None;
    }
    match file {
        File::Toml => toml_value(v),
        File::Lua => Some(lua_value(v)),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define_provider(reg, SETTINGS_PRIORITY, Rc::new(Settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toml(lines: &str) -> Option<(Site, usize)> {
        let text = Text::from(lines);
        let line = text.line_of(text.len());
        let start = text.line_range(line).start;
        let before = text.slice(start..text.len()).to_cow().into_owned();
        toml_site(&text, line, &before)
    }

    #[test]
    fn a_toml_value_names_its_option_by_table_and_key() {
        let value = |name: &str, quote| Site::Value {
            quote,
            name: name.to_owned(),
            file: File::Toml,
        };
        assert_eq!(
            toml("[ui]\nline_numbers = \"rel"),
            Some((value("ui.line_numbers", Some('"')), 16))
        );
        assert_eq!(
            toml("[ui]\n\"a.b\" = ").map(|(s, _)| s),
            Some(value("ui.a.b", None))
        );
        assert_eq!(
            toml("['ui'] # display\n'line_numbers' = ").map(|(s, _)| s),
            Some(value("ui.line_numbers", None))
        );
        assert_eq!(toml("[ui]\n[[items]]\nline_numbers = "), None);
        assert_eq!(toml("[ui]\n[broken\nline_numbers = "), None);
        assert_eq!(toml("[ui"), Some((Site::Table(None), 1)));
        assert_eq!(toml("['ui"), Some((Site::Table(Some('\'')), 2)));
        assert_eq!(toml("['ui'] # note\n'line_numbers' "), None);
        let key = |table, quote| Site::Key {
            table,
            quote: Some(quote),
        };
        assert_eq!(toml("'ui.line_n"), Some((key(None, '\''), 1)));
        assert_eq!(toml("ui.\"line_n"), Some((key(Some("ui".into()), '"'), 4)));
        assert_eq!(toml("[ui]\n'line_n"), Some((key(Some("ui".into()), '\''), 1)));
        assert_eq!(
            toml("ui.font = ").map(|(s, _)| s),
            Some(value("ui.font", None)),
            "a dotted key at the top"
        );
        assert_eq!(
            toml("ui . \"font\" = ").map(|(s, _)| s),
            Some(value("ui.font", None))
        );
        assert_eq!(
            toml("ui.fo").map(|(s, _)| s),
            Some(Site::Key {
                table: None,
                quote: None
            })
        );
        assert_eq!(
            toml("[agents.claude]\nx = "),
            None,
            "a dotted header is an option's table value"
        );
    }

    #[test]
    fn lua_completes_paths_values_and_names() {
        assert_eq!(lua_site("  ned.opt.pro"), Some((Site::Group, 10)));
        let key = Site::LuaKey {
            group: "prompt".to_owned(),
        };
        assert_eq!(lua_site("ned.opt.prompt.lay"), Some((key, 15)));
        let value = Site::Value {
            name: "prompt.layout".to_owned(),
            quote: Some('"'),
            file: File::Lua,
        };
        assert_eq!(
            lua_site("ned.opt.prompt.layout = \"fl"),
            Some((value.clone(), 25))
        );
        let call = "return ned.option.set ( 'prompt.layout' , \"";
        assert_eq!(lua_site(call), Some((value, call.len())));
        assert_eq!(lua_site("other.ned.option.set('prompt.layout', "), None);
        assert_eq!(lua_site("ned.option.set('prompt.layout', 'list', "), None);
        assert_eq!(lua_site("ned.option.get('prompt.layout', "), None);
        assert_eq!(lua_site("ned.option.set(name, "), None);
        let name = |quote| Site::Name {
            quote,
            lists_only: false,
        };
        assert_eq!(lua_site("ned.option.set(\"ui.th"), Some((name('"'), 16)));
        assert_eq!(lua_site("ned.option.reset('"), Some((name('\''), 18)));
        assert_eq!(lua_site("return ned.option.info 'ui."), Some((name('\''), 24)));
        assert_eq!(lua_site("other.ned.option.info('ui."), None);
        assert_eq!(lua_site("print(\"ui.th"), None);
        assert_eq!(lua_site("local x = 1"), None);
    }

    #[test]
    fn a_name_or_value_must_fit_its_surrounding_quotes() {
        assert_eq!(contents("it's", File::Toml, '\''), None);
        assert_eq!(contents("it's", File::Lua, '\'').as_deref(), Some("it\\'s"));
        assert_eq!(contents("a\"b", File::Toml, '"').as_deref(), Some("a\\\"b"));
    }
}
