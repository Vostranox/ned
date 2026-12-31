// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Snippet definitions from Lua and VS Code snippet files.
//! A snippet can name the mode (`c`, `python`) or the buffer's language (`cpp` for C++).
//! A mode inherits snippets from its ancestors. Global snippets have lowest priority.
//! The nearest mode wins for each key, with the latest definition breaking ties.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{BufferId, ModeId};
use ned_core::Editor;
use ned_core::mode::def::derived_p;
use ned_core::registry::Registrar;
use ned_core::syntax::languages::language_def;
use ned_platform::fs::{FileKind, Vfs};
use serde_json::Value as Json;

pub const DIR: &str = "snippets";
pub const ALL_FILE: &str = "all.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Lua,
    File(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    pub key: Arc<str>,
    pub mode: Option<Arc<str>>,
    pub body: Arc<str>,
    pub doc: Option<Arc<str>>,
    pub origin: Origin,
}

pub type Applying = Arc<[Arc<Snippet>]>;

#[derive(Default)]
pub struct Table {
    snippets: Vec<Arc<Snippet>>,
    applying: RefCell<Vec<(ModeId, Applying)>>,
}

impl Table {
    pub fn is_empty(&self) -> bool {
        self.snippets.is_empty()
    }

    fn change(&mut self, f: impl FnOnce(&mut Vec<Arc<Snippet>>)) {
        f(&mut self.snippets);
        self.applying.get_mut().clear();
    }
}

/// The latest definition wins in `nearest` until its unit goes away.
pub fn define(reg: &mut Registrar<'_>, snippet: Snippet) {
    let unit = reg.unit();
    let ed = reg.editor();
    let snippet = Arc::new(snippet);
    ed.ext
        .get_or_default::<Table>()
        .change(|table| table.push(Arc::clone(&snippet)));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(table) = cx.editor().ext.get_mut::<Table>() {
                table.change(|items| items.retain(|s| !Arc::ptr_eq(s, &snippet)));
            }
        }),
    );
}

pub fn replace_files(ed: &mut Editor, read: Vec<Snippet>) {
    ed.ext.get_or_default::<Table>().change(|table| {
        table.retain(|s| s.origin == Origin::Lua);
        table.extend(read.into_iter().map(Arc::new));
    });
}

fn nearness(ed: &Editor, buffer: BufferId, mode: Option<&str>) -> Option<usize> {
    let Some(mode) = mode else {
        return Some(usize::MAX);
    };
    let b = ed.buffers.get(buffer)?;
    let modes = &ed.reg.modes;
    if let Some(def) = modes.get(b.major)
        && (*def.name == *mode || language_def(ed, buffer).is_some_and(|l| *l.name == *mode))
    {
        return Some(0);
    }
    let ancestor = modes.id(mode)?;
    derived_p(modes, b.major, ancestor).then(|| depth(ed, b.major, ancestor))
}

fn depth(ed: &Editor, mode: ned_base::ModeId, ancestor: ned_base::ModeId) -> usize {
    let mut at = mode;
    for depth in 1..64 {
        let Some(parent) = ed.reg.modes.get(at).and_then(|d| d.parent) else {
            return depth;
        };
        if parent == ancestor {
            return depth;
        }
        at = parent;
    }
    64
}

/// The expansion binding checks on every keypress, so cache per major mode.
pub fn applying(ed: &Editor, buffer: BufferId) -> Applying {
    let (Some(table), Some(major)) = (ed.ext.get::<Table>(), ed.buffers.get(buffer).map(|b| b.major)) else {
        return Arc::from([]);
    };
    if let Some((_, kept)) = table.applying.borrow().iter().find(|(mode, _)| *mode == major) {
        return Arc::clone(kept);
    }
    let found = nearest(ed, buffer, &table.snippets);
    table.applying.borrow_mut().push((major, Arc::clone(&found)));
    found
}

fn nearest(ed: &Editor, buffer: BufferId, snippets: &[Arc<Snippet>]) -> Applying {
    let mut found: Vec<(usize, usize, &Arc<Snippet>)> = snippets
        .iter()
        .enumerate()
        .filter_map(|(order, s)| Some((nearness(ed, buffer, s.mode.as_deref())?, order, s)))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut seen = std::collections::HashSet::with_capacity(found.len());
    let mut out = Vec::with_capacity(found.len());
    for (_, _, s) in found {
        if seen.insert(s.key.as_ref()) {
            out.push(Arc::clone(s));
        }
    }
    Arc::from(out)
}

pub fn longest_key(snippets: &[Arc<Snippet>]) -> usize {
    snippets.iter().map(|s| s.key.len()).max().unwrap_or(0)
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && !key.chars().any(char::is_whitespace)
}

/// A key that starts with a word character must start a word.
pub fn keyed(snippets: &[Arc<Snippet>], before: &str) -> Option<Arc<Snippet>> {
    snippets
        .iter()
        .filter(|s| !s.key.is_empty() && before.ends_with(&*s.key))
        .filter(|s| {
            let rest = &before[..before.len() - s.key.len()];
            let word = |c: char| c.is_alphanumeric() || c == '_';
            !(s.key.starts_with(word) && rest.ends_with(word))
        })
        .max_by_key(|s| s.key.len())
        .cloned()
}

/// Replace comments and trailing commas with blanks to preserve JSON error locations.
fn plain_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let blank = |out: &mut String, c: char| out.push(if c == '\n' { '\n' } else { ' ' });
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => {
                out.push(c);
                while let Some((_, c)) = chars.next() {
                    out.push(c);
                    match c {
                        '\\' => out.extend(chars.next().map(|(_, c)| c)),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '/' if matches!(chars.peek(), Some((_, '/'))) => {
                blank(&mut out, c);
                while let Some((_, c)) = chars.next_if(|(_, c)| *c != '\n') {
                    blank(&mut out, c);
                }
            }
            '/' if matches!(chars.peek(), Some((_, '*'))) => {
                blank(&mut out, c);
                // The `*` that opens the comment does not close it too (`/*/`).
                let mut last = ' ';
                for (_, c) in chars.by_ref().skip(1) {
                    blank(&mut out, c);
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
            }
            ',' if trailing(&text[at + 1..]) => out.push(' '),
            _ => out.push(c),
        }
    }
    out
}

fn trailing(rest: &str) -> bool {
    let mut rest = rest.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("//") {
            rest = after.split_once('\n').map_or("", |(_, r)| r).trim_start();
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map_or("", |(_, r)| r).trim_start();
        } else {
            return rest.starts_with(['}', ']']);
        }
    }
}

pub fn parse_file(path: &Path, mode: Option<&str>, text: &str) -> Result<Vec<Snippet>, String> {
    let json: Json = serde_json::from_str(&plain_json(text)).map_err(|e| e.to_string())?;
    let entries = json.as_object().ok_or("the file is not a JSON object")?;
    let lines = |v: &Json| -> Option<String> {
        match v {
            Json::String(s) => Some(s.clone()),
            Json::Array(items) => {
                let lines: Option<Vec<&str>> = items.iter().map(Json::as_str).collect();
                lines.map(|l| l.join("\n"))
            }
            _ => None,
        }
    };
    // By name, as a later definition of a key replaces an earlier one: the order must not depend on
    // whether serde_json keeps the file's order (its `preserve_order` feature).
    let mut entries: Vec<_> = entries.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut out = Vec::new();
    for (name, entry) in entries {
        let body = entry
            .get("body")
            .and_then(lines)
            .ok_or_else(|| format!("snippet `{name}`: no `body` string or list of lines"))?;
        let keys: Vec<&str> = match entry.get("prefix") {
            Some(Json::String(key)) => vec![key.as_str()],
            Some(Json::Array(keys)) => keys
                .iter()
                .enumerate()
                .map(|(i, key)| {
                    key.as_str()
                        .ok_or_else(|| format!("snippet `{name}`: prefix {} must be a string", i + 1))
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(format!("snippet `{name}`: no `prefix`")),
        };
        let doc = entry
            .get("description")
            .and_then(Json::as_str)
            .map_or_else(|| Arc::from(name.as_str()), Arc::from);
        if let Some(key) = keys.iter().find(|k| !valid_key(k)) {
            return Err(format!(
                "snippet `{name}`: the prefix `{key}` is not a non-empty word without blanks"
            ));
        }
        let body: Arc<str> = Arc::from(body);
        for key in keys {
            out.push(Snippet {
                key: Arc::from(key),
                mode: mode.map(Arc::from),
                body: Arc::clone(&body),
                doc: Some(Arc::clone(&doc)),
                origin: Origin::File(path.to_path_buf()),
            });
        }
    }
    Ok(out)
}

/// A missing directory is empty. Other listing errors leave previous definitions in force.
/// Individual file errors are returned alongside the snippets that loaded.
pub async fn read_dir(vfs: &dyn Vfs, dir: &Path) -> Result<(Vec<Snippet>, Vec<String>), String> {
    let entries = ned_platform::fs::if_present(vfs.list_dir(dir).await)
        .map_err(|err| format!("Snippets directory {}: {err}", dir.display()))?
        .unwrap_or_default();
    let mut names: Vec<String> = entries
        .into_iter()
        .filter(|e| e.stat.kind != FileKind::Dir)
        .filter_map(|e| e.name.into_string().ok())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    let (mut snippets, mut errors) = (Vec::new(), Vec::new());
    for name in names {
        let path = dir.join(&name);
        let mode = name.strip_suffix(".json").filter(|_| name != ALL_FILE);
        let read = vfs
            .read(&path)
            .await
            .map_err(|e| e.to_string())
            .and_then(|bytes| parse_file(&path, mode, &String::from_utf8_lossy(&bytes)));
        match read {
            Ok(read) => snippets.extend(read),
            Err(why) => errors.push(format!("Snippets file {}: {why}", path.display())),
        }
    }
    Ok((snippets, errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_vs_code_snippets() {
        let err = parse_file(
            Path::new("x.json"),
            None,
            r#"{"Bad":{"prefix":["ok",42],"body":"x"}}"#,
        )
        .expect_err("bad prefix");
        assert!(err.contains("Bad") && err.contains("prefix 2"));
        let text = r#"{
            "Cast": { "prefix": "sc", "body": "static_cast<$1>($2)", "description": "static cast" },
            "Loop": { "prefix": ["for", "fori"], "body": ["for ($1) {", "\t$0", "}"] }
        }"#;
        let read = parse_file(Path::new("c++.json"), Some("c++"), text).expect("parsed");
        let keys: Vec<&str> = read.iter().map(|s| &*s.key).collect();
        assert_eq!(keys, ["sc", "for", "fori"]);
        assert_eq!(&*read[0].body, "static_cast<$1>($2)");
        assert_eq!(read[0].doc.as_deref(), Some("static cast"));
        assert_eq!(&*read[1].body, "for ($1) {\n\t$0\n}");
        assert_eq!(read[1].doc.as_deref(), Some("Loop"));
        assert_eq!(read[1].mode.as_deref(), Some("c++"));
        assert!(parse_file(Path::new("x.json"), None, r#"{"a": {"body": "x"}}"#).is_err());
        assert!(parse_file(Path::new("x.json"), None, "[1]").is_err());
        assert!(
            parse_file(
                Path::new("x.json"),
                None,
                r#"{"a": {"prefix": "a b", "body": "x"}}"#
            )
            .is_err(),
            "a key with a blank"
        );
    }

    #[test]
    fn entries_are_read_by_name_whatever_their_order_in_the_file() {
        let text = r#"{
            "Zeta": { "prefix": "x", "body": "zeta" },
            "Alpha": { "prefix": "x", "body": "alpha" }
        }"#;
        let read = parse_file(Path::new("x.json"), None, text).expect("parsed");
        let bodies: Vec<&str> = read.iter().map(|s| &*s.body).collect();
        assert_eq!(bodies, ["alpha", "zeta"], "the later definition, Zeta's, wins");
    }
}
