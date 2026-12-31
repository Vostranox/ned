// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Literal keys need an entry in `tests/doc-keys-allow.txt`. Scoped references must resolve
//! in at least one shipped scheme.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread reads the guides and the allowlist"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use ned_app::headless::{Harness, HarnessOpts};
use ned_core::command::CmdFlags;
use ned_core::editor::Editor;
use ned_core::keymap::Binding;
use ned_core::keymap::describe::{self, KeyNames};
use ned_core::keymap::map::{BoundSlot, SlotKey};
use ned_core::keymap::source;
use ned_core::option::scope::OptScope;
use ned_core::option::store;
use ned_core::value::Value;
use ned_lua::unit;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

const NAMED: [&str; 5] = ["RET", "TAB", "SPC", "DEL", "ESC"];

/// Additional spellings the lint recognizes alongside the editor's key parser.
const ANGLED: [&str; 18] = [
    "return",
    "tab",
    "backtab",
    "escape",
    "backspace",
    "delete",
    "insert",
    "up",
    "down",
    "left",
    "right",
    "home",
    "end",
    "prior",
    "next",
    "menu",
    "mouse-1",
    "mouse-3",
];

fn is_angled(key: &str) -> bool {
    let Some(name) = key.strip_prefix('<').and_then(|k| k.strip_suffix('>')) else {
        return false;
    };
    ANGLED.contains(&name) || SlotKey::parse(key).is_ok()
}

fn is_key(key: &str) -> bool {
    key.chars().count() == 1 || NAMED.contains(&key) || is_angled(key)
}

fn is_literal(word: &str) -> bool {
    let mut rest = word;
    let mut modified = false;
    while rest.len() > 2 && matches!(rest.get(..2), Some("C-" | "M-" | "S-" | "s-" | "H-" | "A-")) {
        rest = &rest[2..];
        modified = true;
    }
    if modified {
        is_key(rest)
    } else {
        NAMED.contains(&rest) || is_angled(rest)
    }
}

fn literals(text: &str, known: &dyn Fn(char, &str) -> bool) -> (Vec<String>, Vec<String>) {
    let mut plain = String::with_capacity(text.len());
    let mut unknown = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        plain.push_str(&rest[..at]);
        let close = match rest.as_bytes().get(at + 1) {
            Some(b'[') => ']',
            Some(b'<') => '>',
            _ => {
                plain.push('\\');
                rest = &rest[at + 1..];
                continue;
            }
        };
        match rest[at + 2..].find(close) {
            Some(len) if !rest[at + 2..at + 2 + len].contains(char::is_whitespace) => {
                let name = &rest[at + 2..at + 2 + len];
                if !known(close, name) {
                    unknown.push(format!("\\{}{name}{close}", &rest[at + 1..at + 2]));
                }
                plain.push_str(" CMD ");
                rest = &rest[at + 3 + len..];
            }
            _ => {
                plain.push_str(&rest[at..at + 2]);
                rest = &rest[at + 2..];
            }
        }
    }
    plain.push_str(rest);
    // A slash separates keys unless it is the key itself (`C-/`).
    let mut split = String::with_capacity(plain.len());
    let mut previous = ' ';
    for c in plain.chars() {
        split.push(match c {
            '…' | '|' => ' ',
            '/' if previous != '-' => ' ',
            c => c,
        });
        previous = c;
    }
    let mut found = Vec::new();
    for word in split.split_whitespace() {
        let trimmed = word
            .trim_start_matches(['`', '\'', '"', '(', '[', '{'])
            .trim_end_matches(['`', '\'', '"', ')', ']', '}', '.', ',', ':', ';', '?', '!']);
        // A key that is itself a closing mark (`C-,`, `C-.`) lost it to the trim.
        let start = word.find(trimmed).unwrap_or(0);
        let restored = match word.get(start..start + trimmed.len() + 1) {
            Some(longer) if trimmed.ends_with('-') => longer,
            _ => trimmed,
        };
        if is_literal(restored) {
            found.push(restored.to_owned());
        }
    }
    (found, unknown)
}

/// Skip fenced code because key literals there are arguments.
fn prose(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

struct Doc {
    place: String,
    text: String,
    unbound: Vec<(String, String)>,
}

/// A `\<map>` scopes subsequent `\[command]` references on the same line.
fn in_maps(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut map: Option<&str> = None;
        let mut rest = line;
        while let Some(at) = rest.find('\\') {
            rest = &rest[at..];
            let close = match rest.as_bytes().get(1) {
                Some(b'[') => ']',
                Some(b'<') => '>',
                _ => {
                    rest = &rest[1..];
                    continue;
                }
            };
            let Some(len) = rest[2..].find(close) else {
                break;
            };
            let name = &rest[2..2 + len];
            if close == '>' {
                map = Some(name);
            } else if let Some(map) = map {
                out.push((map.to_owned(), name.to_owned()));
            }
            rest = &rest[3 + len..];
        }
    }
    out
}

/// Whether a `\[name]` (`]`) or `\<name>` (`>`) names a command or a keymap.
type Known = Box<dyn Fn(char, &str) -> bool>;

/// Assume the binding's condition holds. Scenarios test dispatch in the required editor state.
fn conditional_key(ed: &Editor, map: &str, command: &str) -> bool {
    let (Some(map), Some(command)) = (ed.reg.keymaps.id(map), ed.reg.commands.id(command)) else {
        return false;
    };
    describe::bindings(ed, map).iter().any(|entry| {
        let SlotKey::Keys(seq) = &entry.at else { return false };
        matches!(entry.binding, Binding::When(..))
            && matches!(seq.keys(), [key] if ned_core::keymap::resolve::command_in_maps(ed, &[map], *key) == Some(command))
    })
}

/// Incremental search reads its transient map ahead of the editor override while it is open.
fn check_search(h: &mut Harness, docs: &mut [Doc]) {
    let search = h
        .core()
        .read(|r| KeyNames::focused(r, h.core()).bound_key("search.forward"))
        .expect("the editor reads");
    let Some(search) = search else { return };
    h.keys(&search);
    let abort = h
        .core()
        .read(|r| {
            let mut keys = KeyNames::focused(r, h.core());
            for doc in docs {
                doc.unbound.retain(|(map, command)| {
                    map != "search"
                        || r.editor().reg.keymaps.id(map).is_none()
                        || keys.bound_in(map, command).is_none()
                });
            }
            keys.bound_key("isearch.abort")
        })
        .expect("the editor reads")
        .expect("a key to abort the search");
    h.keys(&abort);
}

fn check_bindings(h: &Harness, docs: &mut [Doc]) {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let mut keys = KeyNames::focused(r, h.core());
            for doc in docs {
                doc.unbound.retain(|(map, command)| {
                    ed.reg.keymaps.id(map).is_none()
                        || (keys.bound_in(map, command).is_none() && !conditional_key(ed, map, command))
                });
            }
        })
        .expect("the editor reads");
}

fn map_doc(name: &str, text: String) -> Doc {
    Doc {
        place: format!("keymap {name}"),
        unbound: in_maps(&text),
        text,
    }
}

fn registry_docs(ed: &Editor) -> Vec<Doc> {
    let mut docs = Vec::new();
    for (_, def) in ed.reg.commands.iter() {
        if !def.flags.contains(CmdFlags::PLACEHOLDER) {
            docs.push(Doc {
                place: format!("command {}", def.name),
                text: def.doc.to_string(),
                unbound: in_maps(&def.doc),
            });
        }
    }
    for (_, def) in ed.reg.options.iter() {
        docs.push(Doc {
            place: format!("option {}", def.name),
            text: def.doc.to_string(),
            unbound: in_maps(&def.doc),
        });
    }
    for (_, def) in ed.reg.modes.iter() {
        docs.push(Doc {
            place: format!("mode {}", def.name),
            text: def.doc.to_string(),
            unbound: in_maps(&def.doc),
        });
    }
    for (_, map) in ed.reg.keymaps.iter() {
        docs.push(map_doc(&map.name, map.doc.to_string()));
    }
    docs
}

fn scheme_harness() -> Harness {
    let mut h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    let reports = h
        .run("scheme", |core| async move { unit::run_scheme(&core, false) })
        .expect("the default scheme ran");
    for report in reports {
        assert!(report.ok(), "{}", report.lines().join("\n"));
    }
    h
}

fn switch(h: &mut Harness, scheme: &str) {
    let option = h
        .core()
        .read(|r| r.editor().reg.options.id("keys.scheme"))
        .expect("the editor reads")
        .expect("keys.scheme is defined");
    let value = Value::Str(Arc::from(scheme));
    h.run("scheme", move |core| async move {
        store::set(&core, option, OptScope::Global, value).await
    })
    .expect("the set finished")
    .unwrap_or_else(|e| panic!("keys.scheme {scheme}: {e}"));
    assert_eq!(
        h.update(|cx| ned_core::keymap::source::active_scheme(cx.editor())),
        scheme
    );
}

/// Collect all schemes' docs first so a later scheme's references can resolve in an earlier one.
fn docs() -> (Vec<Doc>, Known) {
    let mut h = scheme_harness();
    let (docs, commands, maps) = h
        .core()
        .read(|r| {
            let ed = r.editor();
            let mut docs = registry_docs(ed);
            for path in guide_paths() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let text = prose(&fs::read_to_string(&path).expect("a guide"));
                docs.push(Doc {
                    place: format!("guide {name}"),
                    unbound: in_maps(&text),
                    text,
                });
            }
            let commands: BTreeSet<String> =
                ed.reg.commands.iter().map(|(_, d)| d.name.to_string()).collect();
            let maps: BTreeSet<String> = ed.reg.keymaps.iter().map(|(_, m)| m.name.to_string()).collect();
            (docs, commands, maps)
        })
        .expect("the editor reads");
    // Switching `keys.scheme` can add keymap docs or change their wording (a scheme's own `leader.git`).
    let mut docs = docs;
    let mut seen: BTreeSet<(String, String)> =
        docs.iter().map(|d| (d.place.clone(), d.text.clone())).collect();
    let mut maps = maps;
    let schemes = shipped_schemes();
    for scheme in &schemes {
        switch(&mut h, scheme);
        let found = h
            .core()
            .read(|r| {
                let ed = r.editor();
                ed.reg
                    .keymaps
                    .iter()
                    .map(|(_, map)| (map.name.to_string(), map.doc.to_string()))
                    .collect::<Vec<_>>()
            })
            .expect("the editor reads");
        for (name, doc) in found {
            maps.insert(name.clone());
            let entry = map_doc(&name, doc);
            if seen.insert((entry.place.clone(), entry.text.clone())) {
                docs.push(entry);
            }
        }
    }
    for scheme in &schemes {
        switch(&mut h, scheme);
        check_bindings(&h, &mut docs);
        if docs
            .iter()
            .any(|doc| doc.unbound.iter().any(|(map, _)| map == "search"))
        {
            check_search(&mut h, &mut docs);
        }
    }
    let known = move |close: char, name: &str| {
        if close == ']' {
            commands.contains(name)
        } else {
            maps.contains(name)
        }
    };
    (docs, Box::new(known))
}

fn shipped_schemes() -> Vec<String> {
    let mut names: Vec<String> = ned_lua::embed::files()
        .filter_map(|(path, _)| unit::scheme_of(path.strip_prefix(unit::SHIPPED_SCHEMES_DIR)?))
        .map(str::to_owned)
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

fn guide_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = ["docs/guides", "docs/plugins"]
        .into_iter()
        .flat_map(|dir| fs::read_dir(root().join(dir)).expect("the guides"))
        .map(|entry| entry.expect("guide entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    paths.sort();
    paths
}

fn allowed() -> Vec<(String, String)> {
    let text = fs::read_to_string(root().join("tests/doc-keys-allow.txt")).expect("the allowlist");
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(3, " | ").map(str::trim).collect();
        assert!(
            parts.len() == 3 && !parts[2].is_empty(),
            "tests/doc-keys-allow.txt:{}: `place | key | why`, the why given: {line}",
            n + 1
        );
        out.push((parts[0].to_owned(), parts[1].to_owned()));
    }
    out
}

#[test]
fn docs_name_keys_as_they_are_bound_now() {
    let (docs, known) = docs();
    let allow = allowed();
    let mut used = BTreeSet::new();
    let mut problems = BTreeSet::new();
    for doc in &docs {
        let (found, unknown) = literals(&doc.text, &*known);
        for name in unknown {
            problems.insert(format!("{}: {name} names nothing", doc.place));
        }
        for (map, command) in &doc.unbound {
            problems.insert(format!(
                "{}: no binding for {command} in {map} in a shipped scheme",
                doc.place
            ));
        }
        for key in found {
            match allow
                .iter()
                .position(|(place, k)| *place == doc.place && *k == key)
            {
                Some(at) => {
                    used.insert(at);
                }
                None => {
                    problems.insert(format!("{} | {key}", doc.place));
                }
            }
        }
    }
    for (at, (place, key)) in allow.iter().enumerate() {
        if !used.contains(&at) {
            problems.insert(format!(
                "{place} | {key} is allowed but no longer written: drop the entry"
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "keys written as they are: write `\\[command]` (the effective key or palette invocation) or, with a \
         reason, allow them in tests/doc-keys-allow.txt:\n{}",
        problems.into_iter().collect::<Vec<_>>().join("\n")
    );
}

fn code_to_copy() -> Vec<(PathBuf, String)> {
    let mut paths = vec![
        root().join("runtime/lua/ned/templates/init.lua"),
        root().join("crates/ned-ext/src/bin/ned-ext-hello.rs"),
        root().join("crates/ned-ext/src/lib.rs"),
    ];
    let mut dirs: Vec<PathBuf> = [
        "docs/guides",
        "docs/plugins",
        "examples/plugins",
        "examples/mode-lua",
        "examples/settings",
    ]
    .iter()
    .map(|dir| root().join(dir))
    .collect();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).expect("a folder of docs or examples") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path
                .extension()
                .is_some_and(|ext| ext == "md" || ext == "lua" || ext == "toml")
            {
                paths.push(path);
            }
        }
    }
    let mut code: Vec<(PathBuf, String)> = paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("docs or an example");
            (path, text)
        })
        .collect();
    let api = root().join("runtime/lua/meta/ned.lua");
    let text = fs::read_to_string(&api).expect("the Lua API's stubs");
    let (_, example) = text.split_once("`ned.keys.set(").expect("the example binding");
    let (example, _) = example.split_once('`').expect("the example's end");
    code.push((api, example.to_owned()));
    code
}

fn each_shipped_scheme(mut check: impl FnMut(&str, &Editor)) {
    let mut h = scheme_harness();
    for scheme in shipped_schemes() {
        switch(&mut h, &scheme);
        h.update(|cx| check(&scheme, cx.editor()));
    }
}

// Look at every class, including base keys a scheme shadows. Remaps have their own slots.
fn undefined_keys(ed: &Editor) -> Vec<String> {
    let mut problems = Vec::new();
    for (id, map) in ed.reg.keymaps.iter() {
        for (&key, slot) in map.bindings() {
            for (class, mut binding, unit) in slot.classes() {
                while let Binding::When(inner, _) = binding {
                    binding = inner;
                }
                if matches!(binding, Binding::Undefined) {
                    let at = source::origin(ed, id, BoundSlot::Key(key), class, unit)
                        .expect("a shipped key has a source");
                    problems.push(format!("{at}: {key} is undefined, use <remap> <command>"));
                }
            }
        }
    }
    problems
}

#[test]
fn shipped_keys_block_commands_only() {
    each_shipped_scheme(|scheme, ed| {
        let problems = undefined_keys(ed);
        assert!(problems.is_empty(), "{scheme}\n{}", problems.join("\n"));
    });
}

/// Turning a bound key into a prefix would hide its single-key command.
#[test]
fn copied_code_makes_no_prefix_of_a_key_a_scheme_uses() {
    let mut used = Vec::new();
    each_shipped_scheme(|scheme, ed| {
        let global = ed.reg.keymaps.id("global").expect("the global keys");
        let keys: BTreeSet<String> = describe::bindings(ed, global)
            .into_iter()
            .filter(|e| !matches!(e.binding, Binding::Prefix(_)))
            .filter_map(|e| match e.at {
                SlotKey::Keys(seq) if seq.keys().len() == 1 => Some(seq.to_string()),
                _ => None,
            })
            .collect();
        used.push((scheme.to_owned(), keys));
    });
    assert!(!used.is_empty() && used.iter().all(|(_, keys)| !keys.is_empty()));
    let mut problems = BTreeSet::new();
    for (path, code) in code_to_copy() {
        for quoted in code.lines().flat_map(|line| line.split('"').skip(1).step_by(2)) {
            let keys: Vec<&str> = quoted.split_whitespace().collect();
            let [first, _, ..] = keys[..] else { continue };
            if !is_literal(first) || !keys.iter().all(|key| is_literal(key) || is_key(key)) {
                continue;
            }
            for (scheme, taken) in &used {
                if taken.contains(first) {
                    problems.insert(format!(
                        "{}: {quoted} takes {first} from {scheme}",
                        path.display()
                    ));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{}",
        problems.into_iter().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn the_readme_names_commands_ned_has() {
    let read = |path: &str| fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    let commands = read("runtime/lua/meta/commands.gen.lua");
    let readme = prose(&read("README.md"));
    let named: Vec<&str> = readme
        .lines()
        .flat_map(|line| line.split('`').skip(1).step_by(2))
        .map(|name| name.strip_prefix("M-x ").unwrap_or(name))
        .filter(|name| {
            name.split_once('.')
                .is_some_and(|(area, _)| !area.is_empty() && commands.contains(&format!("\"{area}.")))
        })
        .collect();
    assert!(!named.is_empty(), "the README names no command");
    for name in named {
        assert!(commands.contains(&format!("\"{name}\"")), "{name} is no command");
    }
}
