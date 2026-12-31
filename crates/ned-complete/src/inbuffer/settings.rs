// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Completion of the options in the user's configuration files without a language server.

use ned_core::keymap::describe::KeyNames;
use ned_core::option::literal::{lua_value, toml_key, toml_value};
use std::collections::BTreeSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, Pos};
use ned_core::option::def::{OptionDef, default_of, live};
use ned_core::option::{OptType, ScopeMask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{CmdError, Cx, Editor};
use ned_platform::dirs::Dirs;
use ned_store::config::LUA_FILES;
use ned_text::Text;

use super::{CompletionProvider, CompletionRequest, define_provider};
use crate::source::{Candidate, CandidateBatch, CandidateSink, deliver};

/// Prefer registered options to buffer words (100), but let paths (200) win.
pub const SETTINGS_PRIORITY: i32 = 150;

const TOML_FILE: &str = "settings.toml";

/// How far to look back for a table header and ahead for keys, in lines.
const MAX_LINES: u32 = 10_000;

const LUA_OPT: &str = "ned.opt.";

const LUA_NAMED: [&str; 3] = ["set", "get", "reset"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum File {
    Toml,
    Lua,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Site {
    Table,
    Key {
        table: Option<String>,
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
    Name,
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
    let value = value.trim_start();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
    if let Some(delimiter) = quote {
        let escapes = file == File::Lua || delimiter == '"';
        let mut chars = value[1..].chars();
        while let Some(c) = chars.next() {
            if c == delimiter {
                return None;
            }
            if escapes && c == '\\' {
                chars.next();
            }
        }
    }
    Some((
        Site::Value { name, file, quote },
        before.len() - value.len() + usize::from(quote.is_some()),
    ))
}

fn toml_site(text: &Text, line: u32, before: &str) -> Option<(Site, usize)> {
    let trimmed = before.trim_start();
    if let Some(header) = trimmed.strip_prefix('[') {
        if header.starts_with('[') || header.contains(']') {
            return None;
        }
        let name = header.trim_start();
        return is_toml_name(name).then_some((Site::Table, before.len() - name.len()));
    }
    let table = table_above(text, line)?;
    if let Some((key, value)) = trimmed.split_once('=') {
        let key = unquoted(key)?;
        let name = match table {
            Some(table) => format!("{table}.{key}"),
            None => key,
        };
        return value_site(name, File::Toml, before, value);
    }
    // A dot separates the group only at top level. Under `[ui]` it would name a nested field.
    let dotted = table.is_none();
    if !trimmed
        .chars()
        .all(|c| is_key_char(c) || c == '"' || (dotted && c == '.'))
    {
        return None;
    }
    Some((Site::Key { table }, before.len() - trimmed.len()))
}

/// `Some(None)` means top level. Skip arrays, `[faces]` and dotted headers such as
/// `[agents.claude]`, which the loader treats as an option value.
fn table_above(text: &Text, line: u32) -> Option<Option<String>> {
    match header_above(text, line)?.1 {
        Some(Header::Table(name)) if name != "faces" && !name.contains('.') => Some(Some(name)),
        None => Some(None),
        _ => None,
    }
}

/// The first key line and its header. Beyond the scan limit the enclosing table is unknown.
fn header_above(text: &Text, line: u32) -> Option<(u32, Option<Header>)> {
    for l in (line.saturating_sub(MAX_LINES)..line).rev() {
        if let Some(header) = header_of(&text.slice(text.line_range(l)).to_cow()) {
            return Some((l + 1, Some(header)));
        }
    }
    (line <= MAX_LINES).then_some((0, None))
}

enum Header {
    Table(String),
    Array,
}

fn header_of(line: &str) -> Option<Header> {
    let line = line.trim();
    if line.starts_with("[[") {
        return Some(Header::Array);
    }
    let name = line.strip_prefix('[')?.split(']').next()?.trim();
    Some(Header::Table(name.to_owned()))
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
    let Some((first, _)) = header_above(text, line) else {
        return BTreeSet::new();
    };
    let last = text.line_count().max(1).min(line.saturating_add(MAX_LINES));
    let mut set = BTreeSet::new();
    for l in (first..last).filter(|l| *l != line) {
        let content = text.slice(text.line_range(l)).to_cow();
        if l > line && header_of(&content).is_some() {
            break;
        }
        if let Some(key) = content.split_once('=').and_then(|(key, _)| unquoted(key)) {
            set.insert(key);
        }
    }
    set
}

fn lua_site(before: &str) -> Option<(Site, usize)> {
    if let Some(site) = lua_named(before) {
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
    let quote = before.rfind(['"', '\''])?;
    if !before[quote + 1..].chars().all(|c| is_key_char(c) || c == '.') {
        return None;
    }
    let call = before[..quote].trim_end().strip_suffix('(')?.trim_end();
    let named = LUA_NAMED
        .iter()
        .any(|f| call.strip_suffix(f).is_some_and(|c| c.ends_with("ned.option.")));
    named.then_some((Site::Name, quote + 1))
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn is_toml_name(s: &str) -> bool {
    s.chars().all(|c| is_key_char(c) || c == '.')
}

fn unquoted(key: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut rest = key.trim();
    loop {
        rest = rest.trim_start();
        let (part, after) = match rest.strip_prefix('"') {
            Some(quoted) => {
                let end = quoted.find('"')?;
                (&quoted[..end], &quoted[end + 1..])
            }
            None => {
                let end = rest.find('.').unwrap_or(rest.len());
                let part = rest[..end].trim_end();
                if part.is_empty() || !part.chars().all(is_key_char) {
                    return None;
                }
                (part, &rest[end..])
            }
        };
        parts.push(part);
        let after = after.trim_start();
        if after.is_empty() {
            return Some(parts.join("."));
        }
        rest = after.strip_prefix('.')?;
    }
}

/// TOML and `ned.opt.x =` set global values.
fn options<'a>(ed: &'a Editor, site: &Site) -> Vec<&'a OptionDef> {
    let global = matches!(site, Site::Table | Site::Key { .. } | Site::Value { .. });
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
        Site::Table | Site::Group => {
            let groups: BTreeSet<&str> = defs
                .iter()
                .filter_map(|d| d.name.split_once('.'))
                .map(|(group, _)| group)
                .collect();
            groups.into_iter().map(Candidate::new).collect()
        }
        Site::Key { table } => defs
            .iter()
            .filter_map(|d| {
                let key = match (table, d.name.split_once('.')) {
                    (Some(table), Some((group, key))) if group == table => key,
                    (None, _) => &*d.name,
                    _ => return None,
                };
                let written = written_key(key, table.is_none());
                (!set.contains(key)).then(|| described(keys, d, written, File::Toml))
            })
            .collect(),
        Site::LuaKey { group } => defs
            .iter()
            .filter_map(|d| {
                let (g, key) = d.name.split_once('.')?;
                (g == group).then(|| described(keys, d, key.to_owned(), File::Lua))
            })
            .collect(),
        Site::Name => defs
            .iter()
            .map(|d| described(keys, d, d.name.to_string(), File::Lua))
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

fn values(ed: &Editor, def: &OptionDef, file: File, quote: Option<char>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |v: Value| {
        let text = match (quote, &v) {
            (None, _) => literal(&v, file),
            (Some('\''), Value::Str(s)) if file == File::Toml => {
                (!s.contains(['\'', '\n', '\r'])).then(|| s.to_string())
            }
            (Some(delimiter), Value::Str(_)) => literal(&v, file).map(|mut text| {
                // Keep the buffer's quotes and escape for the delimiter Lua actually uses.
                text.pop();
                text.remove(0);
                if delimiter == '\'' {
                    text.replace('\'', "\\'")
                } else {
                    text
                }
            }),
            _ => None,
        };
        if let Some(text) = text
            && !out.contains(&text)
        {
            out.push(text);
        }
    };
    type_values(&def.ty, &mut add);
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
        assert_eq!(toml("[ui"), Some((Site::Table, 1)));
        assert_eq!(
            toml("ui.font = ").map(|(s, _)| s),
            Some(value("ui.font", None)),
            "a dotted key at the top"
        );
        assert_eq!(
            toml("ui . \"font\" = ").map(|(s, _)| s),
            Some(value("ui.font", None))
        );
        assert_eq!(toml("ui.fo").map(|(s, _)| s), Some(Site::Key { table: None }));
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
        assert_eq!(lua_site("ned.opt.prompt.layout = \"fl"), Some((value, 25)));
        assert_eq!(lua_site("ned.option.set(\"ui.th"), Some((Site::Name, 16)));
        assert_eq!(lua_site("ned.option.reset('"), Some((Site::Name, 18)));
        assert_eq!(lua_site("print(\"ui.th"), None);
        assert_eq!(lua_site("local x = 1"), None);
    }
}
