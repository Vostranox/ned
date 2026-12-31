// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask keys --check` checks that every binding is set in the Lua key files,
//! none in Rust, and every shipped key scheme says what it builds on.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};
use crate::tree;

const KEYS: &str = "runtime/lua/ned/keys";

const SCHEMES: &str = "runtime/lua/ned/schemes";

const BASE: &str = "core";

const LIST: &str = "areas";

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let check = args.flag("check");
    args.finish()?;
    if !check {
        return Err(report::usage("usage: cargo xtask keys --check"));
    }
    Ok(report::problems("keys --check", &check_tree(&repo.root)?))
}

fn check_tree(root: &Path) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for (path, file) in tree::files(&root.join("crates"))? {
        if path.ends_with(".rs") && !test_path(&path) {
            let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
            problems.extend(
                rust_bindings(&text)
                    .into_iter()
                    .map(|(line, call)| format!("crates/{path}:{line}: a binding made in Rust: {call}")),
            );
        }
    }
    let areas = lua_files(&root.join(KEYS))?;
    problems.extend(check_list(root, &areas)?);
    problems.extend(check_schemes(&root.join(SCHEMES), &areas)?);
    for (name, text) in lua_texts(&root.join(KEYS))? {
        if loads_a_scheme(&lua_code(&text)) {
            problems.push(format!("{KEYS}/{name}.lua loads a key scheme"));
        }
    }
    Ok(problems)
}

fn test_path(path: &str) -> bool {
    path.split('/')
        .any(|part| matches!(part, "tests" | "benches" | "tests.rs" | "testing.rs"))
}

fn lua_files(dir: &Path) -> Result<Vec<String>> {
    Ok(lua_texts(dir)?.into_iter().map(|(name, _)| name).collect())
}

fn lua_texts(dir: &Path) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".lua"))
        else {
            continue;
        };
        let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        out.push((name.to_owned(), text));
    }
    out.sort();
    Ok(out)
}

fn check_list(root: &Path, areas: &[String]) -> Result<Vec<String>> {
    let path = root.join(KEYS).join(format!("{LIST}.lua"));
    let Some(text) = tree::read_optional(&path)? else {
        return Ok(vec![format!("{KEYS}/{LIST}.lua is missing")]);
    };
    let listed = quoted_list(&String::from_utf8_lossy(&text), "return {");
    let mut problems = Vec::new();
    if listed.first().map(String::as_str) != Some(BASE) {
        problems.push(format!("{KEYS}/{LIST}.lua must list the base `{BASE}` first"));
    }
    for area in areas.iter().filter(|area| *area != LIST) {
        match listed.iter().filter(|l| *l == area).count() {
            0 => problems.push(format!("{KEYS}/{LIST}.lua does not list {area}")),
            1 => {}
            _ => problems.push(format!("{KEYS}/{LIST}.lua lists {area} twice")),
        }
    }
    problems.extend(
        listed
            .iter()
            .filter(|l| !areas.contains(l) || *l == LIST)
            .map(|l| {
                if l == LIST {
                    // The loader drops the list itself before reading its entries.
                    format!("{KEYS}/{LIST}.lua lists itself")
                } else {
                    format!("{KEYS}/{LIST}.lua lists {l}, which has no file")
                }
            }),
    );
    Ok(problems)
}

fn check_schemes(dir: &Path, areas: &[String]) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    for (name, text) in lua_texts(dir)? {
        problems.extend(
            check_scheme(&text, areas)
                .into_iter()
                .map(|why| format!("{SCHEMES}/{name}.lua: {why}")),
        );
    }
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let folder = entry?.path();
        let Some(name) = folder.is_dir().then(|| folder.file_name()?.to_str()).flatten() else {
            continue;
        };
        let files = lua_texts(&folder)?;
        // The loader discovers schemes from Lua files, so an empty folder ships no scheme.
        if files.is_empty() {
            continue;
        }
        if !files.iter().any(|(file, _)| file == "init") {
            problems.push(format!("{SCHEMES}/{name}/ has no init.lua"));
        }
        for (file, text) in files {
            let place = format!("{SCHEMES}/{name}/{file}.lua");
            if file == "init" {
                problems.extend(
                    check_scheme(&text, areas)
                        .into_iter()
                        .map(|why| format!("{place}: {why}")),
                );
            } else if !areas.contains(&file) || file == LIST {
                problems.push(format!(
                    "{place} is named after no area (keys/{LIST}.lua lists them)"
                ));
            } else if loads_a_scheme(&lua_code(&text)) {
                problems.push(format!("{place} loads another key scheme"));
            }
        }
    }
    Ok(problems)
}

fn check_scheme(text: &str, areas: &[String]) -> Vec<String> {
    let code = lua_code(text);
    let mut problems = Vec::new();
    if !code.contains("return {") {
        problems.push("returns no table of the scheme's fields (`return { … }`)".to_owned());
    }
    if loads_a_scheme(&code) {
        problems.push("loads another key scheme (name a parent with `inherits`)".to_owned());
    }
    problems.extend(
        quoted_list(&code, "areas = {")
            .into_iter()
            .filter(|area| !areas.contains(area) || area == LIST)
            .map(|area| format!("uses the key file {area}, which ned does not ship")),
    );
    problems
}

fn lua_code(text: &str) -> String {
    text.lines().map(strip_comment).collect::<Vec<_>>().join("\n")
}

/// Direct loads can hide dependencies that schemes must declare through `inherits`.
fn loads_a_scheme(code: &str) -> bool {
    code.contains("ned.schemes.") || code.contains("ned/schemes/") || code.contains("ned.layouts")
}

fn strip_comment(text: &str) -> &str {
    let mut quote = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match quote {
            Some(_) if c == '\\' => {
                chars.next();
            }
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '-' && chars.peek().is_some_and(|(_, next)| *next == '-') => return &text[..i],
            None => {}
        }
    }
    text
}

fn quoted_list(text: &str, opener: &str) -> Vec<String> {
    let Some(start) = text.find(opener) else {
        return Vec::new();
    };
    let body = &text[start + opener.len()..];
    let body = &body[..body.find('}').unwrap_or(body.len())];
    body.split(',')
        .filter_map(|item| {
            let item = item.trim();
            item.strip_prefix('"')?.strip_suffix('"').map(str::to_owned)
        })
        .collect()
}

/// The calls that bind a map's printable or default slot, whose key is the slot itself.
const SLOT_CALLS: [&str; 4] = [
    "bind_printable(",
    "bind_default(",
    "set_printable(",
    "set_default(",
];

fn rust_bindings(text: &str) -> Vec<(usize, String)> {
    let code = without_test_items(text);
    let mut out = Vec::new();
    for name in std::iter::once("bind(").chain(SLOT_CALLS) {
        let mut from = 0;
        while let Some(found) = code[from..].find(name) {
            let at = from + found;
            from = at + name.len();
            let before = &code[..at];
            // A method (`reg.bind(`) takes the map first, a path (`map::bind(`) the registrar first.
            let keys_arg = if before.ends_with('.') {
                1
            } else if before.ends_with("::") {
                2
            } else {
                continue;
            };
            let Some(args) = call_args(&code[from..]) else {
                continue;
            };
            let binds = args.iter().any(|arg| arg.contains("Binding::"));
            let fixed_key = name != "bind(" || args.get(keys_arg).is_some_and(|arg| fixed(arg));
            if binds && fixed_key {
                let line = code[..at].matches('\n').count() + 1;
                let start = before.rfind(|c: char| c.is_whitespace()).map_or(0, |i| i + 1);
                out.push((line, format!("{}{name}{})", &code[start..at], args.join(", "))));
            }
        }
    }
    out.sort();
    out
}

/// A variable can carry a user's key at runtime. Only literals and constants count as fixed.
fn fixed(arg: &str) -> bool {
    let last = arg.rsplit("::").next().unwrap_or(arg);
    arg.starts_with('"')
        || (last.chars().any(|c| c.is_ascii_uppercase())
            && last
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
}

/// `text` with every `#[cfg(test)]` item blanked out, its newlines kept so lines still count.
fn without_test_items(text: &str) -> String {
    let mut out = text.to_owned();
    let mut from = 0;
    while let Some(found) = out[from..].find("#[cfg(test)]") {
        let start = from + found;
        let rest = &out[start..];
        let end = match (rest.find('{'), rest.find(';')) {
            (Some(brace), semi) if semi.is_none_or(|s| brace < s) => {
                matching_brace(rest, brace).map_or(out.len(), |close| start + close + 1)
            }
            (_, Some(semi)) => start + semi + 1,
            _ => out.len(),
        };
        let blank: String = out[start..end]
            .chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' })
            .collect();
        out.replace_range(start..end, &blank);
        from = start + blank.len();
    }
    out
}

fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        let rest = &bytes[i..];
        match bytes[i] {
            b'/' if rest.starts_with(b"//") => {
                i += rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
                continue;
            }
            b'/' if rest.starts_with(b"/*") => {
                let mut nested = 0usize;
                let mut j = i;
                while j < bytes.len() {
                    if bytes[j..].starts_with(b"/*") {
                        nested += 1;
                        j += 2;
                    } else if bytes[j..].starts_with(b"*/") {
                        nested -= 1;
                        j += 2;
                        if nested == 0 {
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                i = j;
                continue;
            }
            b'r' if raw_string_hashes(rest).is_some() => {
                let hashes = raw_string_hashes(rest).unwrap_or(0);
                let close: Vec<u8> = std::iter::once(b'"')
                    .chain(std::iter::repeat_n(b'#', hashes))
                    .collect();
                let body = i + 2 + hashes;
                i = bytes[body..]
                    .windows(close.len())
                    .position(|w| w == close.as_slice())
                    .map_or(bytes.len(), |at| body + at + close.len());
                continue;
            }
            b'"' => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b'"' {
                    j += if bytes[j] == b'\\' { 2 } else { 1 };
                }
                i = j + 1;
                continue;
            }
            // A lifetime has no closing quote.
            b'\'' => {
                if rest.get(1) == Some(&b'\\') {
                    i += 2 + rest[2..].iter().position(|&b| b == b'\'').map_or(0, |at| at + 1);
                } else if let Some(c) = text[i + 1..].chars().next()
                    && text[i + 1 + c.len_utf8()..].starts_with('\'')
                {
                    i += 2 + c.len_utf8();
                } else {
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn raw_string_hashes(text: &[u8]) -> Option<usize> {
    let hashes = text.get(1..)?.iter().take_while(|&&b| b == b'#').count();
    (text.first() == Some(&b'r') && text.get(1 + hashes) == Some(&b'"')).then_some(hashes)
}

fn call_args(text: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut quote = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quote = false;
            }
            continue;
        }
        match c {
            '"' => quote = true,
            '(' | '[' | '{' => depth += 1,
            ')' if depth == 0 => {
                let last = text[start..i].trim();
                if !last.is_empty() {
                    args.push(last.to_owned());
                }
                return Some(args);
            }
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                args.push(text[start..i].trim().to_owned());
                start = i + 1;
            }
            _ => {}
        }
    }
    None
}
