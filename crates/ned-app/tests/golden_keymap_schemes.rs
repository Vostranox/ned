// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

mod common;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use common::{add_user_scheme, slots_of, unknown_bindings};
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{CancelToken, LanguageId, OptionId, Version};
use ned_core::editor::Editor;
use ned_core::keymap::describe;
use ned_core::keymap::map::{BoundSlot, SlotKey, ancestors, place_at, slot_at};
use ned_core::keymap::resolve::{LookupOpts, Outcome, lookup, lookup_in};
use ned_core::keymap::{Binding, repeat, source};
use ned_core::menu::where_is;
use ned_core::option::scope::OptScope;
use ned_core::option::store;
use ned_core::registry::OwnerClass;
use ned_core::value::Value;
use ned_display::{KeySeq, parse_keys};
use ned_lang::grammar::dynamic::LocalRunner;
use ned_lang::{GrammarConfig, GrammarSpec, Grammars, ParseJob, run_parse};
use ned_lua::unit::{self, UnitOptions};
use ned_text::Text;

/// No scheme is in force until a test chooses one.
fn harness() -> Harness {
    without_scheme(&[])
}

fn without_scheme(files: &[(&str, &str)]) -> Harness {
    Harness::new(HarnessOpts {
        files: files
            .iter()
            .map(|&(name, text)| (name.into(), text.into()))
            .collect(),
        area_keys: false,
        ..HarnessOpts::default()
    })
    .expect("the harness starts")
}

fn try_load(h: &mut Harness, name: &str) -> unit::UnitReport {
    common::run_scheme(h, name).expect("the scheme ran")
}

fn load(h: &mut Harness, name: &str) {
    let report = try_load(h, name);
    assert!(report.ok(), "{}", report.lines().join("\n"));
}

fn load_source(h: &mut Harness, name: &str, source: String) {
    add_user_scheme(h, &format!("{name}.lua"), &source);
    load(h, name);
}

fn option(h: &Harness, name: &str) -> OptionId {
    h.core()
        .read(|r| r.editor().reg.options.id(name))
        .expect("free")
        .expect("the option is defined")
}

fn set(h: &mut Harness, name: &str, value: &str) {
    let id = option(h, name);
    let value = Value::Str(Arc::from(value));
    let set = h
        .run("set", move |core| async move {
            store::set(&core, id, OptScope::Global, value).await
        })
        .expect("the set finished");
    set.expect("the value is valid");
}

fn eval(h: &mut Harness, source: &str) -> Value {
    common::eval_lua(h, "test", source.to_owned()).expect("evaluated")
}

/// Lua drops the earlier value of a repeated field before the keymap loader sees it.
fn duplicate_field(source: &str) -> Option<(String, usize)> {
    let grammars = Grammars::new(GrammarConfig::new(None, Arc::new(LocalRunner)));
    let lua = grammars.load(&GrammarSpec::new("lua")).expect("the Lua grammar");
    let job = ParseJob::new(LanguageId(0), lua, Text::from(source), Version(1));
    let parsed = run_parse(job, &CancelToken::never()).expect("a Lua tree").parsed;
    let mut nodes = vec![parsed.tree.root()];
    while let Some(node) = nodes.pop() {
        let mut fields = HashSet::new();
        for child in node.named_children(&mut node.walk()) {
            nodes.push(child);
            if child.kind() != "field" {
                continue;
            }
            let Some(name) = child.child_by_field_name("name") else {
                continue;
            };
            let text = &source[name.byte_range()];
            let key = match name.kind() {
                "string" => &text[1..text.len() - 1],
                "identifier" if child.start_byte() == name.start_byte() => text,
                _ => continue,
            };
            if !fields.insert(key) {
                return Some((key.to_owned(), name.start_position().row + 1));
            }
        }
    }
    None
}

#[test]
fn key_files_do_not_overwrite_literal_fields() {
    for (path, source) in ned_lua::embed::files() {
        if (path.starts_with(unit::SHIPPED_SCHEMES_DIR) || path.starts_with("ned/keys/"))
            && let Some((key, line)) = duplicate_field(source)
        {
            panic!("{path}:{line}: duplicate {key}");
        }
    }
    for (name, source) in common::KEY_INIT_EXAMPLES.into_iter().chain([common::KEY_SCHEME]) {
        if let Some((key, line)) = duplicate_field(source) {
            panic!("examples/keys/{name}.lua:{line}: duplicate {key}");
        }
    }
}

/// The shared rows that work everywhere or in a typing state. A scheme has all others.
const OWN_ROWS: [&str; 21] = [
    "global <deletechar>",
    "global <down>",
    "global <end>",
    "global <f1>",
    "global <home>",
    "global <left>",
    "global <next>",
    "global <prior>",
    "global <remap> <edit.kill_line>",
    "global <remap> <move.line_end>",
    "global <remap> <move.line_start>",
    "global <right>",
    "global <up>",
    "global C-g",
    "global C-x C-c",
    "global DEL",
    "global M-x",
    "global RET",
    "global TAB",
    "global [printable]",
    "insert ESC",
];

/// A place has its shared rows in one file, apart from those in `core.lua`. A scheme has every key after the
/// leader and repeats no shared row.
#[test]
fn every_key_row_has_one_owner() {
    for name in common::shipped_schemes() {
        let mut h = harness();
        load(&mut h, &name);
        let faults = h.core().read(|r| owner_faults(r.editor())).expect("free");
        assert!(faults.is_empty(), "{name}:\n{}", faults.join("\n"));
    }
}

fn owner_faults(ed: &Editor) -> Vec<String> {
    let (mut faults, mut own) = (Vec::new(), BTreeSet::new());
    let mut files: BTreeMap<&str, source::Origin> = BTreeMap::new();
    for (map, km) in ed.reg.keymaps.iter() {
        // The map behind the first keys of a sequence is called "PLACE KEYS".
        let (place, first) = km.name.split_once(' ').unwrap_or((&km.name, ""));
        for (at, slot) in source::slots(km) {
            let row = |class| {
                let (binding, unit) = slot.get(class)?;
                let inner =
                    matches!(binding, Binding::Prefix(sub) if ed.reg.keymaps.get(*sub)?.implicit_prefix);
                let origin = source::origin(ed, map, at, class, *unit)?;
                (!inner).then_some((binding, origin))
            };
            let key = match at {
                BoundSlot::Key(key) => format!("{first} {key}").trim_start().to_owned(),
                BoundSlot::Remap(id) => {
                    format!("<remap> <{}>", ed.reg.commands.get(id).expect("a command").name)
                }
                BoundSlot::Default => "[t]".to_owned(),
                BoundSlot::Printable => "[printable]".to_owned(),
            };
            let shared = row(OwnerClass::Base).filter(|(_, origin)| origin.file.starts_with("keys/"));
            if let Some((_, origin)) = &shared {
                let text = format!("{place} {key}");
                if ["global", "global-override", "insert", "normal", "special"].contains(&place) {
                    if !OWN_ROWS.contains(&&*text) {
                        faults.push(format!("{origin}: {text} belongs to a scheme"));
                    }
                    own.insert(text);
                } else if place.starts_with("leader") {
                    faults.push(format!("{origin}: {text} belongs to a scheme"));
                } else if &*origin.file != "keys/core.lua" {
                    let known = files.entry(place).or_insert_with(|| origin.clone());
                    if known.file != origin.file {
                        faults.push(format!("{origin}: {place} already has keys in {known}"));
                    }
                }
            }
            let Some((binding, origin)) = row(OwnerClass::Scheme) else {
                continue;
            };
            if let Some((same, at)) = shared
                && describe::binding_text(ed, same) == describe::binding_text(ed, binding)
            {
                faults.push(format!("{origin}: {place} {key} repeats {at}"));
            }
            if matches!(binding, Binding::Hide) && !hides(ed, place, &key) {
                faults.push(format!("{origin}: {place} {key} hides nothing"));
            }
        }
    }
    faults.extend(
        OWN_ROWS
            .iter()
            .filter(|row| !own.contains(**row))
            .map(|row| format!("no shared row for {row}")),
    );
    faults
}

/// Whether `false` in a scheme has a shared row or one of a wider place to hide.
fn hides(ed: &Editor, place: &str, key: &str) -> bool {
    let map = ed.reg.keymaps.id(place).expect("the place");
    let at = SlotKey::parse(key).expect("a key");
    slot_at(ed, map, &at).is_some_and(|slot| slot.get(OwnerClass::Base).is_some())
        || ancestors(ed, map)
            .into_iter()
            .any(|wider| slot_at(ed, wider, &at).is_some())
}

/// Read the merged rows before the leader is added. Two spellings of a key, or
/// two paths through a shared prefix, can refer to the same slot.
fn check_rows(h: &mut Harness, name: &str, existing: &HashSet<String>) {
    let rows = eval(
        h,
        r#"
        local layouts = require "ned.layouts"
        local scheme = layouts.load(layouts.active())
        local rows = {}
        -- Parents and layer targets get ids even when they are misspelled.
        local function reference(map)
            if not (scheme.maps[map] or (scheme.keymaps or {})[map]) then
                rows[#rows + 1] = { map }
            end
        end
        for _, layer in pairs(scheme.layers or {}) do reference(layer.map) end
        for _, map in ipairs(scheme.replace or {}) do reference(map) end
        for _, spec in pairs(scheme.keymaps or {}) do
            for _, parent in ipairs(spec.parents or {}) do reference(parent) end
        end
        local alt = scheme.maps.leader and ned.option.get("keys.leader_alt")
        for map, bindings in pairs(scheme.maps) do
            for keys, row in pairs(bindings) do
                -- The leader replaces the scheme's row for its key.
                if map ~= "global" or keys ~= alt then
                    local prefix = type(row) == "table" and row.keymap or nil
                    rows[#rows + 1] = { map, keys, prefix }
                end
            end
        end
        if scheme.maps.leader then
            assert(next(scheme.maps.leader), "empty leader")
            local states = ned.option.get("keys.leader_states")
            assert(#states > 0 or alt, "no way to open the leader")
            for _, state in ipairs(states) do
                rows[#rows + 1] = { state, ned.option.get("keys.leader"), "leader" }
            end
            if alt then
                rows[#rows + 1] = { "global", alt, "leader" }
                rows[#rows + 1] = { "prompt", alt, "leader" }
            end
        end
        for _, group in ipairs(scheme.repeats) do
            local starts = false
            for key, row in pairs(group.rows) do
                if key ~= "timeout" and (type(row) ~= "table" or row.repeats ~= false) then
                    starts = true
                end
            end
            assert(starts, "repeat group with no starting command")
        end
        return rows
    "#,
    );
    let Value::List(rows) = rows else {
        panic!("{name}: expected key rows")
    };
    h.core()
        .read(|r| {
            let ed = r.editor();
            let mut seen = HashSet::new();
            for row in rows.iter() {
                let Value::List(fields) = row else {
                    panic!("invalid row {row:?}")
                };
                let map = fields[0].as_str().expect("a map");
                if fields.len() == 1 {
                    assert!(existing.contains(map), "{name}: unknown map {map}");
                    continue;
                }
                let keys = fields[1].as_str().expect("a key");
                let root = ed
                    .reg
                    .keymaps
                    .id(map)
                    .unwrap_or_else(|| panic!("{name}: unknown map {map}"));
                let at = SlotKey::parse(keys).expect("a key");
                let place = place_at(ed, root, &at).unwrap_or_else(|| panic!("{name}: hidden {map} {keys}"));
                assert!(seen.insert(place), "{name}: duplicate {map} {keys}");
                let binding = slot_at(ed, root, &at)
                    .and_then(|slot| slot.get(OwnerClass::Scheme))
                    .unwrap_or_else(|| panic!("{name}: missing {map} {keys}"));
                if let Some(prefix) = fields.get(2).and_then(Value::as_str) {
                    assert!(
                        matches!(&binding.0, Binding::Prefix(id) if Some(*id) == ed.reg.keymaps.id(prefix)),
                        "{name}: {map} {keys} does not open {prefix}"
                    );
                }
                if let Binding::Prefix(id) = &binding.0 {
                    let target = ed.reg.keymaps.get(*id).expect("prefix map");
                    assert!(
                        !target.is_empty() || !target.parents.is_empty(),
                        "{name}: empty prefix {}",
                        target.name
                    );
                }
            }
            for group in repeat::groups(ed) {
                let mut keys = HashSet::new();
                for (key, _) in &group.def.rows {
                    assert!(keys.insert(key), "{name}: duplicate repeat key {key}");
                }
            }
        })
        .expect("free");
}

fn check_scheme(h: &mut Harness, name: &str) {
    let existing = h
        .core()
        .read(|r| {
            r.editor()
                .reg
                .keymaps
                .iter()
                .map(|(_, km)| km.name.to_string())
                .collect()
        })
        .expect("free");
    let prior = messages(h);
    let report = try_load(h, name);
    assert!(
        report.ok() && report.diagnostics.is_empty(),
        "{}",
        report.lines().join("\n")
    );
    h.settle();
    assert_eq!(
        eval(h, r#"return require("ned.layouts").active()"#),
        Value::from(name)
    );
    for class in [OwnerClass::Base, OwnerClass::Scheme] {
        let unknown = h.update(|cx| unknown_bindings(cx.editor(), class));
        assert!(unknown.is_empty(), "{name} binds unknown commands: {unknown:?}");
    }
    check_rows(h, name, &existing);
    let log = messages(h);
    for line in log.strip_prefix(&prior).unwrap_or(&log).lines() {
        // State bindings can shadow another layer independently of scheme loading.
        let conflict = line.contains(" shadows ");
        assert!(
            !line.contains("[ned][error]") && (!line.contains("[ned][warning]") || conflict),
            "{name}: {line}"
        );
    }
    let interrupts = h.interrupt_keys();
    assert!(!interrupts.is_empty(), "{name}: no interrupt key");
    assert_eq!(
        interrupts.len(),
        interrupts.iter().collect::<HashSet<_>>().len(),
        "{name}: duplicate interrupt"
    );
    for commands in [
        &["keyboard.quit_dwim"][..],
        &["command.execute"],
        &["file.save"],
        &["file.find"],
        &["editor.exit"],
        &["help.help", "help.search", "help.describe_key"],
    ] {
        common::key_for(h, commands);
    }
}

fn check_typing(h: &mut Harness, name: &str) {
    // The printable slot has no single key for where-is to list.
    if eval(h, "return ned.modal.current()") == Value::from("normal") {
        let insert = common::key_for(h, &["modal.insert"]);
        h.keys(&insert).settle();
    }
    h.type_text("hello").settle();
    assert_eq!(
        eval(h, "return ned.buffer.current():text()"),
        Value::from("hello"),
        "{name}"
    );
}

#[test]
fn shipped_and_example_schemes_load_and_reach_basic_commands() {
    let names = common::shipped_schemes();
    assert_eq!(names, ["emacs", "ned-adv360"]);
    for name in names {
        let mut h = harness();
        check_scheme(&mut h, &name);
        // The README uses this core key with every shipped layout.
        assert_eq!(
            eval(&mut h, r#"return ned.keymap.lookup("M-x").cmd"#),
            Value::from("command.execute"),
            "{name}"
        );
        for (command, keys) in [("jump.back", "M-,"), ("jump.forward", "C-M-,")] {
            assert_eq!(
                common::key_for(&h, &[command]),
                keys,
                "{name} names the lookup key"
            );
            let args = format!(r#"return ned.keymap.get("global", "{keys}").args"#);
            assert_eq!(
                eval(&mut h, &args),
                Value::List(vec![Value::from("lookup")].into()),
                "{name} {keys}"
            );
        }
        let sheet = h
            .core()
            .read(|r| source::reference(r, h.core(), &[]))
            .expect("free");
        assert!(sheet.contains("\n## global\n"), "{name}'s key sheet:\n{sheet}");
        check_typing(&mut h, &name);
    }
    let (name, source) = common::KEY_SCHEME;
    let mut h = harness();
    add_user_scheme(&mut h, &format!("{name}.lua"), source);
    check_scheme(&mut h, name);
    check_typing(&mut h, name);
}

const SAMPLE: &str = r#"return {
    options = {
        ["keys.interrupt_keys"] = { "<f10>", "<f11>" },
        ["keys.leader_states"] = { "normal" },
        ["keys.leader"] = "<f4>",
        ["keys.leader_alt"] = "<f6>",
    },
    initial_states = { plain = "normal" },
    keymaps = { leader = { doc = "Test leader." } },
    maps = {
        global = { ["<f5>"] = "file.find", ["M-x"] = false, ["<f12>"] = "command.execute" },
        leader = { s = "file.save" },
        normal = { x = "move.right", ["<remap> <edit.self_insert>"] = "undefined" },
    },
    repeats = { { v = "window.shrink", w = { cmd = "window.enlarge", repeats = false } } },
}"#;

#[test]
fn ned_is_usable_without_a_scheme() {
    let mut h = without_scheme(&[("a.txt", "one\n")]);
    h.keys("M-x").type_text("file.find").keys("RET");
    h.type_text("a.txt").keys("RET");
    h.keys("<end>").type_text("!?").keys("<left> DEL RET");
    assert_eq!(h.buffer("a.txt"), "one\n?\n");
    h.keys("C-g");
    assert_eq!(h.echo().as_deref(), Some("Cancelled"));

    h.keys("<f1> b");
    assert!(h.buffer("Help").contains("help.describe_bindings"));
    h.keys("q").type_text("back");
    assert_eq!(h.buffer("a.txt"), "one\nback?\n", "q closed the help page");
}

fn sample() -> Harness {
    let mut h = harness();
    add_user_scheme(&mut h, "sample.lua", SAMPLE);
    load(&mut h, "sample");
    set(&mut h, "keys.scheme", "sample");
    h
}

fn scheme_slots(h: &Harness) -> Vec<(String, String, Binding)> {
    h.core()
        .read(|r| slots_of(r.editor(), OwnerClass::Scheme))
        .expect("free")
}

fn enter(cx: &mut ned_core::cx::Cx<'_>, state: &str) -> ned_base::ViewId {
    let ed = cx.editor();
    let frame = ed.focused_frame().expect("a frame");
    let view = ed.focused_view(frame).expect("a window");
    let buffer = ed.views.get(view).expect("the window").buffer;
    let id = ned_core::modal::state::named(ed, state).expect("the state");
    ned_core::modal::enter(cx, buffer, id).expect("the state is entered");
    view
}

fn resolve(h: &mut Harness, state: &str, keys: &str) -> String {
    h.update(|cx| {
        let view = enter(cx, state);
        let seq = parse_keys(keys).expect("keys");
        let ed = cx.editor();
        let found = lookup_in(ed, view, seq.keys(), LookupOpts::default());
        outcome_name(ed, &found.outcome)
    })
}

fn outcome_name(ed: &Editor, outcome: &Outcome) -> String {
    match outcome {
        Outcome::Command(id) => ed
            .reg
            .commands
            .get(*id)
            .map_or_else(|| "?".to_owned(), |d| d.name.to_string()),
        Outcome::Prefix => "prefix".to_owned(),
        Outcome::Undefined | Outcome::Aborted => "undefined".to_owned(),
        Outcome::Unknown(name) => format!("unknown {name}"),
    }
}

/// Settings builds all its pages together. Git generates its menus on demand.
fn load_menus(h: &mut Harness) -> Vec<Arc<str>> {
    use ned_core::menu::engine;
    use ned_core::registry::Registrar;
    use ned_git_ui::menus::{MenuContext, generate, menu_names, read_menu};

    h.keys("M-x").type_text("settings.menu").keys("RET");
    h.update(engine::close_all);
    ned_git_ui::commit::ensure_menus(h.core()).expect("static Git menus");
    let data: Vec<_> = menu_names(h.core())
        .expect("Git menus")
        .iter()
        .map(|name| read_menu(h.core(), name).expect("menu").expect("definition"))
        .collect();
    h.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("Git menus");
        let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
        for menu in &data {
            if engine::spec(reg.editor(), &menu.name).is_none() {
                let spec = generate(reg.editor(), menu, &MenuContext::default()).spec;
                engine::define_generated(&mut reg, spec).expect("generated menu");
            }
        }
        engine::names(reg.editor())
    })
}

#[test]
fn every_menu_owns_the_letters_in_every_state() {
    use ned_core::keymap::layer::LayerKind;
    use ned_core::menu::engine;

    for scheme in common::shipped_schemes() {
        let mut h = harness();
        load(&mut h, &scheme);
        let menus = load_menus(&mut h);
        for required in [
            "settings.options.git",
            "git.commit",
            "git.dispatch",
            "conflict",
            "dir.yank",
            "lsp.menu",
        ] {
            assert!(menus.iter().any(|name| &**name == required), "{required}");
        }
        let states: Vec<_> = h.update(|cx| {
            cx.editor()
                .reg
                .states
                .iter()
                .map(|(_, s)| Arc::clone(&s.name))
                .collect()
        });
        for state in states {
            let view = h.update(|cx| enter(cx, &state));
            for name in &menus {
                h.update(|cx| engine::start(cx, name)).expect("open menu");
                let core = h.core();
                core.read(|r| {
                    for c in ('a'..='z').chain('A'..='Z').chain(['é', 'ß', '字']) {
                        let key = ned_display::Key::char(c);
                        let found = lookup(r, core, view, &[key], LookupOpts::default());
                        let answer = outcome_name(r.editor(), &found.outcome);
                        let in_menu = found
                            .source
                            .is_some_and(|s| matches!(s.layer.kind, LayerKind::Transient(_)));
                        let allowed = matches!(
                            answer.as_str(),
                            "menu.dispatch" | "menu.quit" | "prefix" | "undefined"
                        );
                        assert!(in_menu && allowed, "{scheme} {state} {name} {key} ran {answer}");
                    }
                })
                .expect("free");
                h.update(engine::close);
            }
        }
    }
}

fn messages(h: &Harness) -> String {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let buf = ed.messages.buffer?;
            let text = ed.buffers.get(buf)?.text();
            Some(text.slice(0..text.len()).to_string())
        })
        .expect("free")
        .unwrap_or_default()
}

fn scheme_option(h: &Harness) -> Value {
    let id = option(h, "keys.scheme");
    h.core()
        .read(|r| store::effective(r.editor(), id, &OptScope::Global))
        .expect("free")
}

#[test]
fn a_late_option_failure_restores_interrupts() {
    let mut h = sample();
    add_user_scheme(
        &mut h,
        "broken.lua",
        r#"return {
        inherits = "sample",
        options = { ["keys.interrupt_keys"] = { "<f7>" }, ["keys.key_hints_page_key"] = "C-x C-f" },
    }"#,
    );
    set(&mut h, "keys.scheme", "broken");
    h.settle();
    let log = messages(&h);
    assert!(
        log.contains("is not one key") && log.contains("keeping sample"),
        "{log}"
    );
    assert_eq!(scheme_option(&h), Value::from("sample"));
    assert_eq!(
        &**h.interrupt_keys(),
        parse_keys("<f10> <f11>").expect("interrupts").keys()
    );
    eval(
        &mut h,
        r#"
        ned.command.define("test.wait", { doc = "Wait for a key.", run = function() ned.sleep(600) end })
        ned.keys.set("global", "<f9>", "test.wait")
    "#,
    );
    for (key, stops) in [("<f7>", false), ("<f10>", true), ("<f11>", true)] {
        h.keys("<f9>");
        assert!(h.core().services().interrupt.gate_held());
        h.keys(key);
        assert_eq!(h.core().services().interrupt.gate_held(), !stops, "{key}");
        h.settle();
    }
}

#[test]
fn a_scheme_rolls_back_with_its_unit() {
    let mut h = sample();
    let unit = h
        .core()
        .read(|r| {
            let ed = r.editor();
            let id = ed.reg.keymaps.id("leader")?;
            describe::bindings(ed, id)
                .into_iter()
                .find(|e| e.class == OwnerClass::Scheme)
                .map(|e| e.unit)
        })
        .expect("free")
        .expect("a scheme binding");
    h.update(|cx| ned_core::unit::rollback(cx, unit));
    assert!(
        scheme_slots(&h).is_empty(),
        "rolling the scheme back leaves its class empty"
    );
    assert_eq!(resolve(&mut h, "modeless", "<f5>"), "undefined");
}

const BARE: &str = "return {}";
const AREA_KEYS: &str = r#"return { areas = require "ned.keys.areas" }"#;

#[test]
fn saved_compact_leaders_work_at_startup_and_after_a_scheme_change() {
    let mut h = harness();
    let config = h.isolation().dirs().config().to_path_buf();
    fs::create_dir_all(&config).expect("configuration directory");
    fs::write(
        config.join(unit::SETTINGS_FILE),
        r#"[keys]
scheme = "ned-adv360"
leader = "<f21> zz"
leader_alt = "C-c zz"
"#,
    )
    .expect("saved leaders");
    let reports = h
        .run("startup", move |core| async move {
            let settings = unit::run_settings(&core, &config).await.expect("saved settings");
            assert!(settings.ok(), "{:?}", settings.lines());
            unit::run_scheme(&core, true)
        })
        .expect("startup");
    for report in reports {
        assert!(report.ok(), "{:?}", report.lines());
    }
    assert_eq!(resolve(&mut h, "normal", "<f21> z z"), "prefix");
    for scheme in ["ned-adv360", "emacs"] {
        set(&mut h, "keys.scheme", scheme);
        assert_eq!(
            eval(&mut h, "return require('ned.layouts').active()"),
            Value::from(scheme)
        );
        eval(
            &mut h,
            r#"
            local get = ned.keymap.get
            assert(ned.option.get("keys.leader_alt") == "C-c zz")
            assert(get("global", "C-c z z").name == "leader")
            assert(get("prompt", "C-c z z").name == "leader")
            assert(get("terminal-input", "C-c z z").name == "leader:terminal-input")
            assert(get("terminal-copy-override", "C-c z z x") == "modal.normal_toggle")
        "#,
        );
    }
    set(&mut h, "keys.leader_alt", "[t]");
    eval(
        &mut h,
        r#"
        local get = ned.keymap.get
        assert(get("global", "[ t ]").name == "leader")
        assert(get("terminal-input", "[ t ]").name == "leader:terminal-input")
        assert(get("terminal-input", "[t]") == "terminal.send_typed")
    "#,
    );
}

/// The two lists of keys in `keys/terminal.lua`.
#[test]
fn a_leader_wins_over_the_keys_a_shipped_scheme_binds_in_a_terminal() {
    for name in common::shipped_schemes() {
        let mut h = harness();
        load(&mut h, &name);
        for (place, after) in [("terminal-input", ""), ("terminal-copy", " x")] {
            let keys = eval(
                &mut h,
                &format!(
                    r#"
                    local keys = {{}}
                    for key in pairs(require("ned.layouts").load({name:?}).maps[{place:?}]) do
                        if not key:find("^<remap>") then keys[#keys + 1] = key end
                    end
                    return keys
                "#
                ),
            );
            let Value::List(keys) = keys else {
                panic!("{name}: no keys in {place}")
            };
            for key in keys.iter().filter_map(Value::as_str) {
                // ned-adv360 has M-, for itself, even as a leader.
                if key == "M-," {
                    continue;
                }
                set(&mut h, "keys.leader_alt", key);
                let leader = format!("return ned.keymap.get('{place}-override', '{key}{after}') ~= nil");
                assert_eq!(eval(&mut h, &leader), Value::from(true), "{name}: {place} {key}");
            }
        }
    }
}

#[test]
fn changing_a_leader_and_switching_schemes_releases_the_old_keys() {
    let mut h = sample();
    assert_eq!(resolve(&mut h, "normal", "<f4> s"), "file.save");
    assert_eq!(resolve(&mut h, "modeless", "<f6> s"), "file.save");
    set(&mut h, "keys.leader", "<f8>");
    assert_eq!(resolve(&mut h, "normal", "<f8> s"), "file.save");
    assert_eq!(resolve(&mut h, "normal", "<f4>"), "undefined");
    add_user_scheme(&mut h, "bare.lua", BARE);
    set(&mut h, "keys.scheme", "bare");
    assert!(scheme_slots(&h).is_empty());
    assert_eq!(
        eval(&mut h, "return ned.modal.current()"),
        Value::from("modeless")
    );
    assert_eq!(resolve(&mut h, "modeless", "x"), "edit.self_insert");
    set(&mut h, "keys.scheme", "sample");
    assert_eq!(eval(&mut h, "return ned.modal.current()"), Value::from("normal"));
    assert_eq!(resolve(&mut h, "normal", "x"), "move.right");
}

fn area_fixture() -> Harness {
    let mut h = harness();
    run_unit(
        &mut h,
        "keys global",
        OwnerClass::Base,
        r#"
        ned.keymap.set("global", "<f15> a", "move.left")
        ned.keymap.set("search", "<f16>", "isearch.repeat_forward")
        ned.keys.repeats { a = "move.left" }
    "#,
    );
    run_unit(
        &mut h,
        "keys dir",
        OwnerClass::Base,
        r#"
        ned.keymap.set("global", "<f15> b", "file.find")
        ned.keymap.set("global", "<f17>", "file.save")
        ned.keys.repeats { b = "file.find" }
    "#,
    );
    h
}

#[test]
fn hiding_an_area_keeps_shared_prefixes_and_other_areas_repeat_groups() {
    let mut h = area_fixture();
    let grouped = |h: &Harness, command: &str| {
        h.core()
            .read(|r| repeat::group_of(r.editor(), command).is_some())
            .expect("free")
    };
    assert!(grouped(&h, "move.left"));
    load_source(&mut h, "some", r#"return { areas = { "dir" } }"#.into());
    assert_eq!(resolve(&mut h, "modeless", "<f15> a"), "undefined");
    assert_eq!(resolve(&mut h, "modeless", "<f15> b"), "file.find");
    assert!(!grouped(&h, "move.left"));
    assert!(grouped(&h, "file.find"));

    run_user(
        &mut h,
        "stack",
        r#"
        narrow = ned.keymap.base_set { base = "core", keys = {} }
        wide = ned.keymap.base_set { base = "core", keys = { "dir" } }
    "#,
    );
    assert_eq!(resolve(&mut h, "modeless", "<f15> b"), "undefined");
    run_user(&mut h, "unstack", "narrow:remove()");
    assert_eq!(resolve(&mut h, "modeless", "<f15> b"), "file.find");
    assert_eq!(resolve(&mut h, "modeless", "<f15> a"), "undefined");
    run_user(&mut h, "end", "wide:remove()");
    load_source(&mut h, "all", AREA_KEYS.into());
    assert!(grouped(&h, "move.left"));
    assert_eq!(resolve(&mut h, "modeless", "<f15> a"), "move.left");
}

#[test]
fn scheme_definitions_leave_with_their_bindings_even_on_failure() {
    let leader = |h: &Harness| {
        h.core()
            .read(|r| {
                let maps = &r.editor().reg.keymaps;
                let map = maps.get(maps.id("leader").expect("leader")).expect("the map");
                (Arc::clone(&map.doc), map.parents.clone())
            })
            .expect("free")
    };
    let mut h = harness();
    load(&mut h, "emacs");
    let before = leader(&h);
    let maps = r#"keymaps = { leader = { doc = "Mine.", parents = { "help-prefix" } } }"#;
    add_user_scheme(&mut h, "mine.lua", &format!("return {{ {maps} }}"));
    set(&mut h, "keys.scheme", "mine");
    assert_eq!(&*leader(&h).0, "Mine.");
    assert_ne!(leader(&h).1, before.1);
    set(&mut h, "keys.scheme", "emacs");
    assert_eq!(leader(&h), before);
    add_user_scheme(
        &mut h,
        "bad.lua",
        &format!(
            r#"return {{ {maps}, maps = {{ global = {{ a = "file.save", ["a b"] = "file.find" }} }} }}"#
        ),
    );
    set(&mut h, "keys.scheme", "bad");
    assert!(messages(&h).contains("cannot load bad"));
    assert_eq!(leader(&h), before);
}

#[test]
fn a_suffix_in_init_follows_the_scheme_that_actually_loaded() {
    for selected in ["ned-adv360", "bad"] {
        let mut h = harness();
        load(&mut h, "emacs");
        add_user_scheme(
            &mut h,
            "bad.lua",
            r#"return { maps = { global = { a = true } } }"#,
        );
        let init = format!(
            r#"
            ned.opt.keys.scheme = "{selected}"
            saved = ned.keys.set("leader", "a c", "file.save")
            ned.keys.set("leader", "a c", "file.find"):remove()
        "#
        );
        let report = h
            .run("init", move |core| async move {
                unit::run_source(&core, "init.lua", init.as_bytes(), &UnitOptions::startup())
            })
            .expect("init");
        assert!(report.ok(), "{:?}", report.lines());
        h.settle();
        assert_eq!(resolve(&mut h, "modeless", "M-m a c"), "file.save");
        let original = if selected == "bad" {
            assert_eq!(scheme_option(&h), Value::from("emacs"));
            "agents.cancel"
        } else {
            assert_eq!(resolve(&mut h, "modeless", "M-m z c"), "agents.cancel");
            "buffer.kill_current"
        };
        eval(&mut h, "saved:remove()");
        assert_eq!(resolve(&mut h, "modeless", "M-m a c"), original);
    }
}

#[test]
fn shared_openers_route_children_only_while_selected() {
    let mut h = harness();
    load_source(&mut h, "bare", BARE.into());
    for (parent, map, path, target, key) in [
        ("emacs", "global", "<f1> d", "help-prefix", "d"),
        ("ned-adv360", "file-in-git", "C-x v ,", "git-hunk-prefix", ","),
    ] {
        for (name, selection, routed) in [
            ("selected", String::new(), true),
            ("excluded", "areas = {},".to_owned(), false),
            ("replaced", format!("replace = {{ {map:?} }},"), false),
        ] {
            load_source(
                &mut h,
                name,
                format!(
                    "return {{ inherits = {parent:?}, {selection} maps = {{ [{map:?}] = {{ [{path:?}] = false }} }} }}"
                ),
            );
            let hidden = format!("return ned.keymap.get({target:?}, {key:?}) == false");
            assert_eq!(eval(&mut h, &hidden), Value::from(routed), "{parent} {name}");
            let path = format!("return ned.keymap.get({map:?}, {path:?}) == false");
            assert_eq!(eval(&mut h, &path), Value::from(true), "{parent} {name}");
        }
    }
}

#[test]
fn a_prefix_can_outlive_its_optional_description() {
    let mut h = harness();
    let mine = |description: &str, cmd: &str| {
        format!(
            r#"return {{ {description}
        maps = {{ global = {{ ["<f8>"] = {{ keymap = "mine.group" }} }},
                   ["mine.group"] = {{ s = {cmd} }} }}
    }}"#
        )
    };
    let doc = r#"keymaps = { ["mine.group"] = { doc = "Notes." } },"#;
    load_source(&mut h, "mine", mine("", r#""file.save""#));
    set(&mut h, "keys.scheme", "mine");
    add_user_scheme(&mut h, "bad.lua", &mine(doc, "true"));
    set(&mut h, "keys.scheme", "bad");
    assert_eq!(scheme_option(&h), Value::from("mine"));
    assert_eq!(resolve(&mut h, "modeless", "<f8> s"), "file.save");
    for (description, command) in [(doc, "file.find"), ("", "file.save")] {
        add_user_scheme(&mut h, "mine.lua", &mine(description, &format!("{command:?}")));
        h.update(|cx| {
            cx.emit(
                ned_core::event::EventKind::Custom(source::SCHEME_SAVED.into()),
                None,
                vec![Value::from("mine")],
            )
        });
        h.settle();
        assert_eq!(resolve(&mut h, "modeless", "<f8> s"), command);
    }
}

#[test]
fn a_named_prefix_routes_each_suffix_to_the_map_it_opens() {
    let mut h = harness();
    add_user_scheme(
        &mut h,
        "parent.lua",
        r#"return {
        inherits = "emacs", maps = { ["leader.agents"] = { f = { keymap = "leader.files" } } }
    }"#,
    );
    load_source(
        &mut h,
        "mine",
        r#"return { inherits = "parent", maps = {
        leader = {
            ["a n"] = false,
            ["a f n"] = "undefined",
            ["a  f d"] = "file.save",
            ["a f r x"] = "file.find",
        },
    } }"#
            .into(),
    );
    assert_eq!(
        eval(
            &mut h,
            r#"local r = ned.keys.describe("leader.agents", "n")
        return r.binding == false and r.line == 3 and r.file:match("mine.lua$") ~= nil"#
        ),
        Value::from(true)
    );
    assert_eq!(
        eval(&mut h, r#"return ned.keys.describe("leader.files", "n").binding"#),
        Value::from("undefined")
    );
    for (keys, command) in [
        ("a n", "undefined"),
        ("a f n", "undefined"),
        ("a f d", "file.save"),
        ("f d", "file.save"),
        ("a f r x", "file.find"),
    ] {
        assert_eq!(
            resolve(&mut h, "modeless", &format!("M-m {keys}")),
            command,
            "{keys}"
        );
    }
    run_user(
        &mut h,
        "init.lua",
        r#"ned.keys.set("leader", "a n", "file.save")
        ned.keys.set("leader", "a f d", false)
        ned.keys.set("leader", "a f r", "undefined")"#,
    );
    assert_eq!(resolve(&mut h, "modeless", "M-m a n"), "file.save");
    assert_eq!(resolve(&mut h, "modeless", "M-m f d"), "undefined");
    assert_eq!(resolve(&mut h, "modeless", "M-m f r"), "undefined");
    assert_eq!(
        eval(
            &mut h,
            r#"return ned.keymap.get("leader","a",{class="user"}) == nil"#
        ),
        Value::from(true)
    );
    set(&mut h, "keys.scheme", "ned-adv360");
    assert_eq!(resolve(&mut h, "modeless", "M-m z n"), "file.save");
    assert_ne!(resolve(&mut h, "modeless", "M-m a n"), "file.save");
}

#[test]
fn ambiguous_suffixes_name_the_source_and_destination() {
    let mut h = harness();
    for rows in [
        r#"leader = { ["a n"] = false }, ["leader.agents"] = { n = "file.find" }"#,
        r#"leader = { a = { keymap = "leader.agents", when = "list.browsing" }, ["a n"] = false }"#,
        r#"leader = { ["a n"] = { cmd = "file.find", when = "no.such.condition" } }"#,
    ] {
        add_user_scheme(
            &mut h,
            "clash.lua",
            &format!(
                r#"return {{ inherits = "emacs", maps = {{
            {rows}
        }} }}"#
            ),
        );
        let report = try_load(&mut h, "clash").lines().join("\n");
        assert!(
            report.contains("clash.lua:2") && report.contains("leader.agents"),
            "{report}"
        );
    }
    add_user_scheme(
        &mut h,
        "dup/init.lua",
        r#"return { maps = { global = { ["C-x C-f"] = false } } }"#,
    );
    add_user_scheme(
        &mut h,
        "dup/global.lua",
        r#"return { global = { ["C-x  C-f"] = "file.find" } }"#,
    );
    let report = try_load(&mut h, "dup").lines().join("\n");
    assert!(
        report.contains("init.lua:1") && report.contains("global.lua:1"),
        "{report}"
    );
}

#[test]
fn terminal_leader_suffixes_keep_their_shipped_siblings() {
    for parent in common::shipped_schemes() {
        let mut h = harness();
        load_source(
            &mut h,
            "mine",
            format!(
                r#"return {{
            inherits = {parent:?}, maps = {{ ["terminal-input"] = {{ ["M-m q"] = "terminal.copy_mode" }} }}
        }}"#
            ),
        );
        assert_eq!(resolve(&mut h, "char", "M-m q"), "terminal.copy_mode");
        assert_eq!(resolve(&mut h, "char", "M-m C-q"), "terminal.send_quoted");
        set(&mut h, "keys.leader_alt", "<f8>");
        assert_eq!(resolve(&mut h, "char", "<f8> q"), "terminal.copy_mode");
        assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
        set(&mut h, "keys.leader_alt", "M-m");
        load_source(
            &mut h,
            "replace",
            format!(
                r#"return {{
            inherits = {parent:?}, maps = {{ ["terminal-input"] = {{ ["M-m"] = "terminal.copy_mode" }} }}
        }}"#
            ),
        );
        assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.copy_mode");
    }
}

#[test]
fn terminal_leader_tracks_live_keys_and_their_removal() {
    let mut h = harness();
    load_source(&mut h, "terminal", r#"return { areas = { "terminal" } }"#.into());
    assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
    run_user(
        &mut h,
        "add",
        r#"key = ned.keys.set("leader:terminal-input", "q", "terminal.copy_mode")"#,
    );
    assert_eq!(resolve(&mut h, "char", "M-m q"), "terminal.copy_mode");
    run_user(
        &mut h,
        "hide",
        r#"hide = ned.keys.unset("leader:terminal-input", "q")"#,
    );
    assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
    eval(&mut h, "hide:remove()");
    assert_eq!(resolve(&mut h, "char", "M-m q"), "terminal.copy_mode");
    eval(&mut h, "key:remove()");
    assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
    let (_, unit) = h
        .run("parent", |core| async move {
            unit::run_source_unit(
                &core,
                "init.lua",
                br#"ned.keys.set("leader", "q", "file.find")"#,
                &UnitOptions::startup(),
            )
        })
        .expect("parent binding");
    assert_eq!(resolve(&mut h, "char", "M-m q"), "file.find");
    h.update(|cx| ned_core::unit::rollback(cx, unit.expect("init registered")));
    assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
}

#[test]
fn only_a_selected_terminal_with_leader_commands_takes_the_input_key() {
    let mut h = harness();
    load_source(
        &mut h,
        "shared",
        r#"return { areas = require "ned.keys.areas" }"#.into(),
    );
    assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
    load_source(
        &mut h,
        "bare",
        r#"return { inherits = "emacs", areas = {} }"#.into(),
    );
    set(&mut h, "keys.leader_alt", "<f8>");
    assert_eq!(
        eval(
            &mut h,
            r#"return ned.keymap.get("terminal-input", "<f8>") == nil
        and ned.keymap.get("terminal-copy", "<f8> x") == nil"#
        ),
        Value::from(true)
    );
    load(&mut h, "emacs");
    assert_eq!(resolve(&mut h, "char", "M-m"), "terminal.send_typed");
    assert_eq!(resolve(&mut h, "char", "<f8>"), "prefix");
    load_source(
        &mut h,
        "replaced",
        r#"return { inherits = "emacs", replace = { "terminal-input" } }"#.into(),
    );
    assert_eq!(
        eval(
            &mut h,
            r#"return ned.keymap.get("terminal-input", "<f8>") == nil"#
        ),
        Value::from(true)
    );
    load_source(
        &mut h,
        "help",
        r#"return { areas = { "help" }, replace = { "global" } }"#.into(),
    );
    assert_eq!(resolve(&mut h, "modeless", "<f1>"), "undefined");
}

#[test]
fn a_scheme_that_fails_to_activate_leaves_the_one_in_force() {
    let mut h = sample();
    let before = resolution(&h);
    for (name, source) in [
        ("typo", r#"return { areas = { "magitt" } }"#),
        ("oldfield", r#"return { base = "core", areas = {} }"#),
        (
            "clash",
            r#"return { maps = { global = { ["C-x C-c"] = "editor.exit", ["C-x C-c q"] = "keyboard.quit" } } }"#,
        ),
    ] {
        add_user_scheme(&mut h, &format!("{name}.lua"), source);
        set(&mut h, "keys.scheme", name);
        assert_eq!(
            scheme_option(&h),
            Value::Str(Arc::from("sample")),
            "{name}: the value went back"
        );
        let log = messages(&h);
        let report = log
            .lines()
            .find(|line| line.starts_with(&format!("keys.scheme: cannot load {name} ")))
            .unwrap_or_else(|| panic!("{name}: no report in:\n{log}"));
        assert!(report.ends_with("; keeping sample"), "{report}");
        assert_eq!(resolution(&h), before, "{name}");
    }
}

fn set_row_shown(h: &Harness, map: &str, keys: &str) -> bool {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let id = ed.reg.keymaps.id(map).expect("the map");
            slot_at(ed, id, &SlotKey::parse(keys).expect("keys"))
                .and_then(|slot| slot.get(OwnerClass::Base))
                .is_some()
        })
        .expect("free")
}

#[test]
fn hides_stack_and_end_in_either_order() {
    let mut h = area_fixture();
    run_user(
        &mut h,
        "user set",
        r#"user_set = ned.keymap.base_set { base = "core", keys = require "ned.keys.areas", replace = { "search" } }"#,
    );
    load_source(&mut h, "bare", BARE.to_owned());
    assert!(!set_row_shown(&h, "search", "<f16>") && !set_row_shown(&h, "global", "<f17>"));
    add_user_scheme(&mut h, "area-keys.lua", AREA_KEYS);
    set(&mut h, "keys.scheme", "area-keys");
    assert!(set_row_shown(&h, "global", "<f17>"), "the scheme's hide ended");
    assert!(
        !set_row_shown(&h, "search", "<f16>"),
        "the user's hide still holds isearch's rows"
    );
    run_user(&mut h, "user end", "user_set:remove()");
    assert!(
        set_row_shown(&h, "search", "<f16>"),
        "and gives them back when it ends"
    );
    run_user(
        &mut h,
        "user sets",
        r#"narrow = ned.keymap.base_set { base = "core", keys = require "ned.keys.areas", replace = { "search" } }
           wide = ned.keymap.base_set { base = "core", keys = {} }"#,
    );
    run_user(&mut h, "user narrow end", "narrow:remove()");
    assert!(
        !set_row_shown(&h, "search", "<f16>"),
        "keys = {{}} still hides it"
    );
    run_user(&mut h, "user wide end", "wide:remove()");
    assert!(set_row_shown(&h, "search", "<f16>") && set_row_shown(&h, "global", "<f17>"));
}

/// Each slot in lookup order, stopping at the first unconditional binding.
fn resolution(h: &Harness) -> BTreeMap<String, String> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let mut out = BTreeMap::new();
            for (_, km) in ed.reg.keymaps.iter() {
                let mut add = |at: String, slot: &ned_core::keymap::map::Slot| {
                    let mut tried: Vec<String> = Vec::new();
                    for (_, binding, _) in slot.choices() {
                        let row = describe::binding_text(ed, binding);
                        if tried.last() != Some(&row) {
                            tried.push(row);
                        }
                        if !matches!(binding, Binding::When(..)) {
                            break;
                        }
                    }
                    if !tried.is_empty() {
                        out.insert(format!("{} {at}", km.name), tried.join(", else "));
                    }
                };
                for (key, slot) in km.bindings() {
                    add(key.to_string(), slot);
                }
                for (command, slot) in km.remaps() {
                    let name = ed.reg.commands.get(*command).map_or("?", |d| &d.name);
                    add(format!("<remap> <{name}>"), slot);
                }
                add("[t]".to_owned(), km.default_slot());
                add("[printable]".to_owned(), km.printable_slot());
            }
            out
        })
        .expect("free")
}

fn run_user(h: &mut Harness, name: &str, source: &str) {
    run_unit(h, name, OwnerClass::User, source);
}

fn run_unit(h: &mut Harness, name: &str, class: OwnerClass, source: &str) {
    let (unit_name, source) = (name.to_owned(), source.to_owned());
    let opts = UnitOptions {
        startup: false,
        class,
        ..UnitOptions::startup()
    };
    let report = h
        .run("user", move |core| async move {
            unit::run_source(&core, &unit_name, source.as_bytes(), &opts)
        })
        .expect("the unit ran");
    assert!(report.ok(), "{}", report.lines().join("\n"));
}

fn export(h: &mut Harness) -> String {
    let fields = h
        .run("fields", |core| async move {
            ned_edit::keymap_export::active_fields(&core)
        })
        .expect("the fields were read")
        .expect("valid active scheme");
    h.core()
        .read(|r| ned_edit::keymap_export::scheme_text(r.editor(), "sample", &fields))
        .expect("free")
        .expect("exportable scheme")
}

fn differences(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Vec<String> {
    before
        .iter()
        .filter(|(at, b)| after.get(*at) != Some(*b))
        .map(|(at, b)| format!("{at}: {b} became {:?}", after.get(at)))
        .chain(
            after
                .iter()
                .filter(|(at, _)| !before.contains_key(*at))
                .map(|(at, b)| format!("{at}: {b} is new")),
        )
        .collect()
}

#[test]
fn export_of_a_scheme_reimports_to_the_same_resolution() {
    let mut h = harness();
    // Preload the exported scheme's name and deferred Git commands so both inventories match.
    add_user_scheme(&mut h, "exported.lua", "return {}");
    load_source(&mut h, "sample", SAMPLE.into());
    assert!(where_is::every(h.core()).iter().any(|m| &*m.name == "git.commit"));
    run_user(
        &mut h,
        "user keys",
        r#"ned.keymap.set("global", "<f5>", { cmd = "buffer.switch", when = "region.inactive" })
           ned.keymap.define("key-hints-custom", { doc = "User keys." })
           ned.keymap.set("key-hints-custom", "a", "buffer.switch")"#,
    );
    let before = resolution(&h);
    assert!(before.contains_key("key-hints-custom a"));
    assert!(
        before
            .get("global <f5>")
            .is_some_and(|tried| tried == "buffer.switch (when region.inactive holds), else file.find"),
        "{:?}",
        before.get("global <f5>")
    );
    let text = export(&mut h);
    assert!(!text.contains("PLN-"));
    for line in [
        "Every scheme starts from the core keys (keys/core.lua) and may replace or hide them",
        "Uncomment a row to change it in this scheme",
        r#"-- scheme.maps["global"]["C-g"] = ned.cmd.keyboard.quit_dwim"#,
        r#"-- scheme.maps["global"]["C-x C-c"] = ned.cmd.editor.exit"#,
        r#"-- scheme.maps["global"]["[printable]"] = ned.cmd.edit.self_insert"#,
        r#"-- scheme.maps["menu"]["[t]"] = { cmd = "undefined", when = "menu.letter" }"#,
        r#"-- scheme.maps["menu"]["[printable]"] = { cmd = "undefined", when = "menu.letter" }"#,
        r#"-- scheme.maps["prompt"]["RET"] = ned.cmd.prompt.submit"#,
        r#"-- scheme.maps["question"]["C-g"] = ned.cmd.prompt.abort"#,
        r#"-- scheme.maps["yes-or-no"]["C-g"] = ned.cmd.prompt.abort"#,
        r#"-- scheme.maps["prompt:rename"]["DEL"] = ned.cmd.edit.delete_backward_dwim"#,
        r#"ned.keymap.set("menu","#,
        r#"require("ned.git.menus")"#,
        "keys.key_hints_page_key",
        "keys.key_hints_next_key",
        "keys.key_hints_previous_key",
        "ned.keys.repeats",
        "keys.repeat_timeout",
        "keys.interrupt_keys",
        "Rescue",
    ] {
        assert!(text.contains(line), "missing {line}");
    }
    assert_eq!(text.matches("-- scheme.maps[").count(), 13);
    assert!(text.contains("  areas = {},\n"), "{text}");
    assert!(
        text.contains("  initial_states = {"),
        "the scheme's initial states"
    );
    assert!(
        text.contains("[\"keys.leader_alt\"] = \"<f6>\""),
        "and its options"
    );
    assert!(text.contains("[\"leader\"] = { doc = "), "the maps' docs");
    assert!(
        text.contains("  repeats = {\n") && text.contains("[\"v\"] = ned.cmd.window.shrink,"),
        "the scheme's repeat groups"
    );
    assert!(
        !text.contains("-- ["),
        "every row of the test set can be written:\n{}",
        text.lines()
            .filter(|l| l.contains("-- ["))
            .collect::<Vec<_>>()
            .join("\n")
    );
    load_source(&mut h, "exported", text.clone());
    let differ = differences(&before, &resolution(&h));
    assert!(
        differ.is_empty(),
        "the export resolves differently:\n{}",
        differ.join("\n")
    );
    assert_eq!(text, export(&mut h), "the exported set exports to the same file");
}

#[test]
fn fresh_exports_keep_conditional_personal_keys_and_their_fallbacks() {
    use ned_text::RegionState;
    for scheme in common::shipped_schemes() {
        let mut original = harness();
        load(&mut original, &scheme);
        run_user(
            &mut original,
            "init.lua",
            r#"
            ned.keys.set("global", "C-x C-s", { cmd = "undefined", when = "region.inactive" })
            ned.keys.set("global", "C-x C-f", { cmd = false, when = "region.inactive" })
            ned.keys.set("global", "C-x s", { cmd = "buffer.switch", when = "region.inactive" })
        "#,
        );
        let mut fresh = harness();
        load_source(&mut fresh, "exported", export(&mut original));
        for h in [&mut original, &mut fresh] {
            assert_eq!(
                eval(
                    h,
                    r#"local get = ned.keymap.get
                    return get("global", "C-x C-s").cmd == "undefined"
                       and get("global", "C-x C-f").cmd == false"#
                ),
                Value::from(true)
            );
            assert_eq!(resolve(h, "modeless", "C-x C-s"), "undefined");
            assert_eq!(resolve(h, "modeless", "C-x C-f"), "undefined");
            assert_eq!(resolve(h, "modeless", "C-x s"), "buffer.switch");
            h.update(|cx| {
                let view = enter(cx, "modeless");
                let ed = cx.editor();
                let buffer = ed.views[view].buffer;
                ed.flush(buffer);
                ed.views[view].sels.set_region(RegionState::Active);
            });
            assert_eq!(resolve(h, "modeless", "C-x C-s"), "file.save");
            assert_eq!(resolve(h, "modeless", "C-x C-f"), "file.find");
            assert_eq!(resolve(h, "modeless", "C-x s"), "file.save_some");
        }
    }
}

#[test]
fn a_saved_export_can_load_before_init_defines_its_commands() {
    let mut original = harness();
    load(&mut original, "emacs");
    let define =
        r#"ned.command.define("user.insert_date", { doc = "Insert the date.", run = function() end })"#;
    run_user(
        &mut original,
        "init.lua",
        &format!(
            r#"{define}
        ned.keys.set("global", "C-c i", ned.cmd.user.insert_date)"#
        ),
    );
    let mut fresh = harness();
    let config = config_dir(&fresh);
    fs::create_dir_all(config.join("keys")).expect("personal keys");
    fs::write(config.join("keys/exported.lua"), export(&mut original)).expect("export");
    fs::write(
        config.join(unit::SETTINGS_FILE),
        "[keys]\nscheme = \"exported\"\n",
    )
    .expect("settings");
    fs::write(config.join("init.lua"), define).expect("init");
    let reports = fresh
        .run("startup", move |core| async move {
            core.update(|cx| unit::defer_keymap_checks(cx.editor()))
                .expect("free");
            let settings = unit::run_settings(&core, &config).await.expect("settings");
            let mut reports = vec![settings];
            reports.extend(unit::run_scheme(&core, true));
            reports.extend(unit::run_init(&core, &config, &UnitOptions::startup()).await);
            unit::finish_startup_keymaps(&core, &mut reports).await;
            reports
        })
        .expect("startup");
    for report in reports {
        assert!(report.ok(), "{:?}", report.lines());
    }
    assert_eq!(
        eval(&mut fresh, "return require('ned.layouts').active()"),
        Value::from("exported")
    );
    assert_eq!(resolve(&mut fresh, "modeless", "C-c i"), "user.insert_date");
}

#[test]
fn an_export_restores_the_rows_covered_by_both_leaders() {
    let mut h = harness();
    load_source(
        &mut h,
        "mine",
        r#"return { inherits = "emacs",
        maps = { normal = { ["<f7>"] = ned.cmd.file.find } },
    }"#
        .into(),
    );
    set(&mut h, "keys.leader", "<f7>");
    eval(&mut h, r#"ned.option.set("keys.leader_states", { "normal" })"#);
    h.settle();
    run_user(
        &mut h,
        "init.lua",
        r#"ned.keys.set("global", "<f19>", function() end)"#,
    );
    let text = export(&mut h);
    assert!(text.contains(r#"-- Omitted ["<f19>"]"#) && !text.contains("lambda@"));
    let mut fresh = harness();
    load_source(&mut fresh, "exported", text);
    assert_eq!(resolve(&mut fresh, "normal", "<f7>"), "prefix");
    set(&mut fresh, "keys.leader", "<f9>");
    set(&mut fresh, "keys.leader_alt", "<f8>");
    assert_eq!(resolve(&mut fresh, "normal", "<f7>"), "file.find");
    assert_eq!(resolve(&mut fresh, "normal", "<f9>"), "prefix");
    assert_eq!(resolve(&mut fresh, "modeless", "M-m"), "move.indentation");
    assert_eq!(resolve(&mut fresh, "modeless", "<f8>"), "prefix");
    eval(&mut fresh, r#"ned.option.set("keys.leader_states", {})"#);
    fresh.settle();
    assert_ne!(resolve(&mut fresh, "normal", "<f9>"), "prefix");
}

fn export_answers(h: &mut Harness, keys: &[KeySeq]) -> BTreeMap<String, String> {
    use ned_core::keymap::resolve::layers;
    use ned_term::manager::{self, Placement, TermKind, TermSpec};
    let mut out = BTreeMap::new();
    let mut record = |h: &mut Harness, situation: &str, place: &str| {
        h.settle();
        let core = h.core();
        core.read(|r| {
            let ed = r.editor();
            let frame = ed.focused_frame().expect("a frame");
            let view = ned_core::prompt::buffer::question_elsewhere(ed, frame)
                .map(|(_, v)| v)
                .or_else(|| ed.focused_view(frame))
                .expect("the receiving view");
            let maps = layers(r, core, view);
            assert!(
                maps.iter().any(|layer| ed
                    .reg
                    .keymaps
                    .name_of(layer.keymap)
                    .is_some_and(|n| &**n == place)),
                "{situation}: missing {place}"
            );
            for seq in keys {
                let found = lookup(r, core, view, seq.keys(), LookupOpts::default());
                let mut answer = outcome_name(ed, &found.outcome);
                if let Some(source) = found.source
                    && let Binding::Command(call) = &source.effective().binding
                {
                    answer.push_str(&format!(" {:?} {:?}", call.args, call.prefix));
                }
                out.insert(format!("{situation} {seq}"), answer);
            }
        })
        .expect("free");
    };
    let open = format!(
        r#"ned.spawn(function() ned.command.run("file.find", {{ {:?} }}) end)"#,
        h.path("notes.txt").to_string_lossy()
    );
    eval(h, &open);
    record(h, "file", "text");
    h.update(|cx| enter(cx, "normal"));
    record(h, "normal", "normal");
    eval(h, r#"ned.spawn(function() ned.prompt.text("Name: ") end)"#);
    record(h, "prompt", "prompt");
    h.keys("C-g M-x");
    record(h, "picker", "picker:commands");
    h.keys("C-g").settle();
    eval(
        h,
        r#"ned.spawn(function() ned.command.run("search.lines", {"needle"}) end)"#,
    );
    record(h, "results", "results");
    let dir = h.path("d");
    eval(h, &format!("ned.dir.open({:?})", dir.to_string_lossy()));
    record(h, "directory", "dir");
    eval(h, &open);
    h.settle();
    set(h, "keys.leader", "<f9>");
    set(h, "keys.leader_alt", "<f8>");
    eval(h, r#"ned.option.set("keys.leader_states", {"normal"})"#);
    h.update(|cx| enter(cx, "normal"));
    record(h, "moved", "normal");
    eval(h, r#"ned.option.set("keys.leader_states", {})"#);
    record(h, "removed", "normal");
    h.update(|cx| enter(cx, "modeless"));
    record(h, "alternate", "text");
    set(h, "keys.leader_alt", "C-h f");
    record(h, "under help", "text");
    set(h, "keys.leader_alt", "M-m");
    if ext::term::call(h, "engine", vec![]).expect("engine") == Value::from("ghostty") {
        let spec = TermSpec {
            name: Arc::from("keys"),
            kind: TermKind::Command,
            argv: ned_platform::test_tools::posix_argv(&["/bin/sh", "-c", "exec cat"]),
            cwd: h.fixture().dir().to_path_buf(),
            env: ned_platform::test_tools::posix_env()
                .into_iter()
                .map(|(k, v)| (k, Some(v)))
                .collect(),
            placement: Placement::Popup,
            state: ned_display::TermState::Char,
            follow: false,
        };
        h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    } else {
        h.update(|cx| enter(cx, "char"));
    }
    record(h, "input", "terminal-input");
    set(h, "keys.leader_alt", "<f8>");
    record(h, "moved input", "terminal-input");
    h.update(|cx| enter(cx, "copy"));
    record(h, "copy", "terminal-copy");
    out
}

#[test]
fn both_shipped_exports_resolve_the_same_keys_in_a_fresh_editor() {
    let start = || {
        Harness::new(HarnessOpts {
            area_keys: false,
            services: ext::services("term"),
            files: vec![
                ("notes.txt".into(), "needle\n".into()),
                ("d/file".into(), "item\n".into()),
            ],
            ..HarnessOpts::default()
        })
        .expect("a harness")
    };
    for name in common::shipped_schemes() {
        let mut original = start();
        load(&mut original, &name);
        let text = export(&mut original);
        assert!(
            !text.contains("-- Omitted"),
            "{name}: {:?}",
            text.lines().filter(|s| s.contains("Omitted")).collect::<Vec<_>>()
        );
        let mut fresh = start();
        load_source(&mut fresh, "exported", text);
        let mut probes = BTreeMap::new();
        for h in [&original, &fresh] {
            h.core()
                .read(|r| {
                    let ed = r.editor();
                    for (map, _) in ned_core::keymap::places::public(ed) {
                        for entry in describe::bindings(ed, map) {
                            if let SlotKey::Keys(seq) = entry.at
                                && !seq.keys().is_empty()
                            {
                                probes.insert(seq.to_string(), seq);
                            }
                        }
                    }
                })
                .expect("free");
        }
        for key in [
            "<f8>", "<f8> x", "<f9>", "M-m", "SPC", "C-M-d", "C-t", "TAB", "ß", "C-h f", "<f1> f",
        ] {
            probes.insert(key.into(), parse_keys(key).expect("keys"));
        }
        let keys: Vec<_> = probes.into_values().collect();
        let before = export_answers(&mut original, &keys);
        if name == "emacs" {
            assert_eq!(before["directory C-t"], "undefined");
            assert!(!before["results TAB"].starts_with("compile.next_message"));
            assert!(before["alternate M-m"].starts_with("move.indentation"));
            assert_eq!(before["under help C-h f"], "prefix");
        }
        let after = export_answers(&mut fresh, &keys);
        let changed = differences(&before, &after);
        assert!(changed.is_empty(), "{name}:\n{}", changed.join("\n"));
    }
}

#[test]
fn both_schemes_export_language_keys_and_a_map_without_metadata() {
    for scheme in ["emacs", "ned-adv360"] {
        let mut h = harness();
        load_source(
            &mut h,
            "custom",
            format!(
                r#"return {{
                    inherits = "{scheme}",
                    keymaps = {{ text = {{ parents = {{ "plain", "my-map" }} }}, ["my-map"] = {{}} }},
                    maps = {{ text = {{ ["<f16>"] = "file.save" }}, ["my-map"] = {{ ["<f19>"] = "file.find" }} }},
                }}"#
            ),
        );
        run_user(
            &mut h,
            "init.lua",
            r#"
            ned.mode.set("text")
            ned.keymap.set("lua", "<f17>", "file.save")
            local map = ned.keymap.ref("my-map")
            ned.keymap.set(map, "b", "buffer.list")
            ned.keymap.set("lua", "<f18>", map)
        "#,
        );
        let before = resolution(&h);
        assert_eq!(resolve(&mut h, "modeless", "<f19>"), "file.find");
        let text = export(&mut h);
        let mut fresh = harness();
        load_source(&mut fresh, "exported", text);
        run_user(&mut fresh, "init.lua", r#"ned.mode.set("text")"#);
        assert_eq!(resolve(&mut fresh, "modeless", "<f19>"), "file.find");
        let after = resolution(&fresh);
        for key in [
            "lua <f17>",
            "lua <f18>",
            "my-map b",
            "global M-u",
            "global C-x C-s",
        ] {
            assert!(before.contains_key(key), "{scheme} {key}");
            assert_eq!(before[key], after[key], "{scheme} {key}");
        }
        assert!(
            fresh
                .core()
                .read(|r| ned_core::keymap::places::independent(r.editor(), "my-map"))
                .expect("free")
        );
    }
}

#[test]
fn a_personal_profile_loads_on_this_lua_backend() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/config/profile.lua");
    let source = fs::read_to_string(&path).expect("the profile");
    let mut h = harness();
    let report = h
        .run("profile", move |core| async move {
            unit::run_source(&core, "init.lua", source.as_bytes(), &UnitOptions::startup())
        })
        .expect("the profile ran");
    assert!(report.ok(), "{}", report.lines().join("\n"));
    let glsl = h
        .core()
        .read(|r| ned_core::mode::named(r.editor(), "my-glsl").is_some())
        .expect("free");
    assert!(glsl, "the profile defines my-glsl");
}

fn config_dir(h: &Harness) -> PathBuf {
    h.core()
        .read(|r| {
            r.editor()
                .ext
                .get::<ned_platform::dirs::Dirs>()
                .map(|d| d.config().to_path_buf())
        })
        .expect("free")
        .expect("a configuration directory")
}

#[test]
fn inherits_in_a_circle_is_refused_at_once() {
    let mut h = harness();
    add_user_scheme(&mut h, "ping.lua", r#"return { inherits = "pong" }"#);
    add_user_scheme(&mut h, "pong.lua", r#"return { inherits = "ping" }"#);
    let report = try_load(&mut h, "ping");
    let text = report.lines().join("\n");
    assert!(
        !report.ok() && text.contains("key scheme ping: inherits go round in a circle"),
        "{text}"
    );
    // Scheme inheritance has no depth limit, so a long chain must pass the cycle check.
    for n in 0..20 {
        let parent = if n == 0 {
            "emacs".to_owned()
        } else {
            format!("deep{}", n - 1)
        };
        add_user_scheme(
            &mut h,
            &format!("deep{n}.lua"),
            &format!("return {{ inherits = {parent:?} }}"),
        );
    }
    load(&mut h, "deep19");
}

#[test]
fn a_scheme_inherits_and_unsets_and_may_replace_a_shipped_one() {
    let mut h = harness();
    add_user_scheme(
        &mut h,
        "parent.lua",
        r#"return { maps = { global = { ["C-x C-f"] = "file.find", ["C-x b"] = "buffer.switch" } } }"#,
    );
    add_user_scheme(
        &mut h,
        "mine.lua",
        r#"return { inherits = "parent", maps = { global = { ["C-c t"] = "terminal.toggle", ["C-x C-f"] = false } } }"#,
    );
    load(&mut h, "mine");
    assert_eq!(resolve(&mut h, "modeless", "C-c t"), "terminal.toggle");
    assert_eq!(resolve(&mut h, "modeless", "C-x C-f"), "undefined", "unset");
    assert_eq!(resolve(&mut h, "modeless", "C-x b"), "buffer.switch", "parent's");
    add_user_scheme(
        &mut h,
        "more.lua",
        r#"return { inherits = "mine", maps = { global = { ["C-c u"] = "undo.undo" } } }"#,
    );
    set(&mut h, "keys.scheme", "more");
    assert_eq!(resolve(&mut h, "modeless", "C-c u"), "undo.undo");
    assert_eq!(resolve(&mut h, "modeless", "C-c t"), "terminal.toggle", "mine's");
    add_user_scheme(&mut h, "folder/init.lua", r#"return { inherits = "parent" }"#);
    add_user_scheme(
        &mut h,
        "folder/dir.lua",
        "return {\n  [\"dir\"] = {\n    [\"E\"] = \"dir.ops_cancel\",\n  },\n}\n",
    );
    set(&mut h, "keys.scheme", "folder");
    let provenance = eval(
        &mut h,
        r#"local d = ned.keys.describe("dir", "E") return d.file .. ":" .. tostring(d.line)"#,
    );
    let file = ned_core::files::visit::abbreviate(&config_dir(&h).join("keys/folder/dir.lua"));
    assert_eq!(provenance, Value::Str(Arc::from(format!("{file}:3"))));
    // A file named like a shipped scheme replaces it, and may inherit the original.
    add_user_scheme(
        &mut h,
        "emacs.lua",
        r#"return { inherits = "emacs", maps = { global = { ["<f9>"] = "undo.redo" } } }"#,
    );
    set(&mut h, "keys.scheme", "emacs");
    assert_eq!(
        resolve(&mut h, "modeless", "<f9>"),
        "undo.redo",
        "the user's emacs"
    );
    common::key_for(&h, &["file.save"]);
}

/// A scheme and its parent are bound together, where a command cannot stand on the beginning of a longer key.
#[test]
fn a_schemes_own_row_beats_an_inherited_one_on_a_shorter_or_longer_key() {
    let mut h = harness();
    add_user_scheme(
        &mut h,
        "parent.lua",
        r#"return {
            options = { ["keys.leader_alt"] = "<f5> a" },
            maps = {
                global = {
                    ["<f5>"] = "undo.undo",
                    ["<f6> a"] = "undo.undo",
                    ["<f6> b c"] = "undo.undo",
                    ["<f7> a"] = "undo.undo",
                    ["<f8>"] = "undo.undo",
                    ["<f9>"] = { keymap = "leader" },
                    ["C-x a"] = "undo.undo",
                },
                leader = { a = "undo.undo" },
            },
        }"#,
    );
    add_user_scheme(
        &mut h,
        "mine.lua",
        r#"return {
            inherits = "parent",
            maps = {
                global = {
                    ["<f6>"] = "undo.redo",
                    ["<f7>"] = false,
                    ["<f8> a"] = "undo.redo",
                    ["<f9> b"] = "undo.redo",
                    ["C-x  a"] = "undo.redo",
                },
            },
        }"#,
    );
    load(&mut h, "mine");
    for (keys, expected) in [
        ("<f5> a a", "undo.undo"),
        ("<f6>", "undo.redo"),
        ("<f7>", "undefined"),
        ("<f8> a", "undo.redo"),
        ("<f9> a", "undo.undo"),
        ("<f9> b", "undo.redo"),
        ("C-x a", "undo.redo"),
    ] {
        assert_eq!(resolve(&mut h, "modeless", keys), expected, "{keys}");
    }
    add_user_scheme(
        &mut h,
        "clash.lua",
        r#"return { maps = { global = { ["<f6>"] = "undo.undo", ["<f6> a"] = "undo.redo" } } }"#,
    );
    let report = try_load(&mut h, "clash").lines().join("\n");
    assert!(
        report.contains("global <f6> is bound to a command, not a prefix"),
        "{report}"
    );
}
