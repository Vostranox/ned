// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rewrite command names as handles so unknown commands fail when the key file loads.

use std::fs;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::{Captures, Regex};

use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};

const SHIPPED: [&str; 2] = ["runtime/lua/ned/keys", "runtime/lua/ned/schemes"];

/// Lua's reserved words, which a handle's path quotes (`ned.cmd.edit["end"]`).
const KEYWORDS: [&str; 22] = [
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in", "local",
    "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

const NAME: &str = r#""([A-Za-z_][\w.\-]*)""#;

/// Each pattern captures the prefix in group 1 and the command name in group 2.
static BINDINGS: LazyLock<[Regex; 5]> = LazyLock::new(|| {
    let quoted = r#""(?:[^"\\]|\\.)*""#;
    [
        format!(r"((?:^|[{{,])\s*\[\s*{quoted}\s*\]\s*=\s*){NAME}"),
        // Skip literal keys like `opts["face"]` that may hold unrelated dotted strings.
        format!(r#"(\[\s*(?:[^"'\s\]]|{quoted}\s*[^\s\]])[^\]]*\]\s*=\s*){NAME}"#),
        format!(r"(\bcmd\s*=\s*){NAME}"),
        format!(r"(\bned\.keymap\.set\(\s*(?:{quoted}|[\w.]+)\s*,\s*{quoted}\s*,\s*){NAME}"),
        format!(r"(\bned\.keymap\.global\(\s*{quoted}\s*,\s*){NAME}"),
    ]
    .map(|pattern| Regex::new(&pattern).unwrap_or_else(|err| panic!("{pattern}: {err}")))
});

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let check = args.flag("check");
    let out = args.value("out")?.map(PathBuf::from);
    let named: Vec<PathBuf> = args.positionals()?.into_iter().map(PathBuf::from).collect();
    let files = if named.is_empty() { shipped(repo)? } else { named };
    if let Some(dir) = &out {
        check_out_names(&files, dir)?;
    }
    let mut by_name = Vec::new();
    for file in &files {
        let source = fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
        let rewritten = rewrite(&source);
        if rewritten == source {
            continue;
        }
        let shown = repo.display_path(file).to_string();
        if check {
            by_name.push(format!("{shown} binds by name"));
            continue;
        }
        let target = match &out {
            Some(dir) => {
                fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
                dir.join(file.file_name().context("a key file without a name")?)
            }
            None => file.clone(),
        };
        fs::write(&target, rewritten).with_context(|| format!("cannot write {}", target.display()))?;
        println!("keys-to-handles: {shown} -> {}", target.display());
    }
    Ok(report::problems("keys-to-handles", &by_name))
}

/// `--out` flattens directories, so a duplicate file name would overwrite an earlier output.
fn check_out_names(files: &[PathBuf], dir: &std::path::Path) -> Result<()> {
    let mut seen = std::collections::BTreeMap::new();
    for file in files {
        let name = file.file_name().context("a key file without a name")?;
        if let Some(other) = seen.insert(name, file) {
            return Err(report::usage(format!(
                "keys-to-handles: {} and {} would both be written to {}",
                other.display(),
                file.display(),
                dir.join(name).display()
            )));
        }
    }
    Ok(())
}

fn shipped(repo: &Repo) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for dir in SHIPPED {
        let dir = repo.path(dir);
        for entry in fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))? {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "lua") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

pub fn rewrite(source: &str) -> String {
    let mut out = String::with_capacity(source.len() + source.len() / 4);
    let mut open = None;
    for line in source.split_inclusive('\n') {
        for (code, part) in split(line, &mut open) {
            if code {
                out.push_str(&rewrite_code(part));
            } else {
                out.push_str(part);
            }
        }
    }
    out
}

fn rewrite_code(code: &str) -> String {
    let mut code = code.to_owned();
    for pattern in BINDINGS.iter() {
        let strings = string_spans(&code);
        code = pattern
            .replace_all(&code, |caps: &Captures<'_>| {
                let name = &caps[2];
                let at = caps.get(0).map_or(0, |m| m.start());
                let quoted = strings.iter().any(|&(start, end)| start <= at && at < end);
                if quoted || name == "undefined" || !name.contains('.') {
                    caps[0].to_owned()
                } else {
                    format!("{}{}", &caps[1], handle(name))
                }
            })
            .into_owned();
    }
    code
}

/// Ignore apparent bindings inside short strings, such as `'cmd = "file.find"'`.
fn string_spans(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let (mut spans, mut quote, mut i) = (Vec::new(), None, 0);
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(_), b'\\') => i += 1,
            (Some((q, start)), c) if c == q => {
                spans.push((start, i + 1));
                quote = None;
            }
            (None, c @ (b'"' | b'\'')) => quote = Some((c, i)),
            _ => {}
        }
        i += 1;
    }
    if let Some((_, start)) = quote {
        spans.push((start, bytes.len()));
    }
    spans
}

/// `true` marks code. Carry the long bracket level across lines (`[[` is 0, `[==[` is 2).
fn split<'a>(line: &'a str, open: &mut Option<usize>) -> Vec<(bool, &'a str)> {
    let bytes = line.as_bytes();
    let mut parts = Vec::new();
    let (mut start, mut i, mut quote) = (0, 0, None);
    while i < bytes.len() {
        if let Some(level) = *open {
            let Some(end) = long_close(bytes, i, level) else {
                parts.push((false, &line[start..]));
                return parts;
            };
            parts.push((false, &line[start..end]));
            (start, i, *open) = (end, end, None);
            continue;
        }
        match (quote, bytes[i]) {
            (Some(_), b'\\') => i += 1,
            (Some(q), c) if c == q => quote = None,
            (None, c @ (b'"' | b'\'')) => quote = Some(c),
            (None, b'-') if bytes.get(i + 1) == Some(&b'-') => {
                if start < i {
                    parts.push((true, &line[start..i]));
                }
                match long_open(bytes, i + 2) {
                    Some(level) => {
                        *open = Some(level);
                        (start, i) = (i, i + 2 + level + 2);
                        continue;
                    }
                    None => {
                        parts.push((false, &line[i..]));
                        return parts;
                    }
                }
            }
            (None, b'[') => {
                if let Some(level) = long_open(bytes, i) {
                    if start < i {
                        parts.push((true, &line[start..i]));
                    }
                    *open = Some(level);
                    (start, i) = (i, i + level + 2);
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if start < bytes.len() {
        parts.push((true, &line[start..]));
    }
    parts
}

fn long_open(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'[') {
        return None;
    }
    let level = bytes[at + 1..].iter().take_while(|&&b| b == b'=').count();
    (bytes.get(at + 1 + level) == Some(&b'[')).then_some(level)
}

fn long_close(bytes: &[u8], from: usize, level: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b']'
            && bytes[i + 1..].iter().take_while(|&&b| b == b'=').count() >= level
            && bytes.get(i + 1 + level) == Some(&b']')
        {
            return Some(i + level + 2);
        }
        i += 1;
    }
    None
}

pub fn handle(name: &str) -> String {
    let mut handle = String::from("ned.cmd");
    for segment in name.split('.') {
        let plain = segment
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !KEYWORDS.contains(&segment);
        if plain {
            handle.push('.');
            handle.push_str(segment);
        } else {
            handle.push_str(&format!("[{segment:?}]"));
        }
    }
    handle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_refuses_two_files_of_one_name() {
        let dir = std::path::Path::new("/out");
        let files = [PathBuf::from("a/edit.lua"), PathBuf::from("b/edit.lua")];
        assert!(check_out_names(&files, dir).is_err());
        check_out_names(&files[..1], dir).unwrap();
    }

    #[test]
    fn bindings_become_handles_and_the_rest_stays() {
        let source = r#"-- A row is `["C-x"] = "file.find"`.
local global = {
  ["C-x C-f"]                = "file.find",
  ["<remap> <edit.newline>"] = "edit.electric_newline",
  ["C-<backspace>"]          = { cmd = "edit.kill_word", prefix = -1 }, -- "edit.kill_word" stays
  ["C-z"]                    = "undefined",
  ["M-q"]                    = false,
  ["C-x a"]                  = ned.keymap.ref("abbrev"),
  ["C-x e"]                  = "edit.end",
}
global[mods .. digit] = "prefix.digit"
ned.keymap.set("multiple-cursors", "C-'", "cursors.hide_unmatched_toggle")
ned.keymap.global("C-c x", "x-y.z_1")
local menu = { { "c", "Copy here", command = "dir.yank_copy" } }
"#;
        let expected = r#"-- A row is `["C-x"] = "file.find"`.
local global = {
  ["C-x C-f"]                = ned.cmd.file.find,
  ["<remap> <edit.newline>"] = ned.cmd.edit.electric_newline,
  ["C-<backspace>"]          = { cmd = ned.cmd.edit.kill_word, prefix = -1 }, -- "edit.kill_word" stays
  ["C-z"]                    = "undefined",
  ["M-q"]                    = false,
  ["C-x a"]                  = ned.keymap.ref("abbrev"),
  ["C-x e"]                  = ned.cmd.edit["end"],
}
global[mods .. digit] = ned.cmd.prefix.digit
ned.keymap.set("multiple-cursors", "C-'", ned.cmd.cursors.hide_unmatched_toggle)
ned.keymap.global("C-c x", ned.cmd["x-y"].z_1)
local menu = { { "c", "Copy here", command = "dir.yank_copy" } }
"#;
        assert_eq!(rewrite(source), expected);
        assert_eq!(rewrite(expected), expected, "a rewritten file stays as it is");
    }

    #[test]
    fn comments_long_strings_and_literal_keys_stay() {
        let mut open = None;
        assert_eq!(
            split(r#"a = "--x" -- c"#, &mut open),
            [(true, r#"a = "--x" "#), (false, "-- c")]
        );
        assert_eq!(split("no comment\n", &mut open), [(true, "no comment\n")]);
        assert_eq!(
            split("a = [==[ x ]] ]==] .. b --[[ c\n", &mut open),
            [
                (true, "a = "),
                (false, "[==[ x ]] ]==]"),
                (true, " .. b "),
                (false, "--[[ c\n")
            ]
        );
        assert_eq!(open, Some(0), "the long comment stays open");
        assert_eq!(
            split("still ]] code\n", &mut open),
            [(false, "still ]]"), (true, " code\n")]
        );
        assert_eq!(open, None);

        let source = r#"--[[ a row: ["C-x C-f"] = "file.find"
  ["C-x b"] = "buffer.switch" ]]
local doc = [==[
  ["C-x k"] = "buffer.kill"
]==]
opts["face"] = "font.lock"
local rows = { ["C-x s"] = "file.save" }
"#;
        let expected = r#"--[[ a row: ["C-x C-f"] = "file.find"
  ["C-x b"] = "buffer.switch" ]]
local doc = [==[
  ["C-x k"] = "buffer.kill"
]==]
opts["face"] = "font.lock"
local rows = { ["C-x s"] = ned.cmd.file.save }
"#;
        assert_eq!(rewrite(source), expected);
    }
}
