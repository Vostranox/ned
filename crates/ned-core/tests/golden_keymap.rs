// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads its vectors from the tree, off any core"
)]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use common::{TestCore, mode_def};
use ned_base::{ModeId, ViewId};
use ned_core::AsyncCx;
use ned_core::buffer::BufferSpec;
use ned_core::command::args::Args;
use ned_core::command::dispatch::{ResolvedCall, dispatch};
use ned_core::command::{ArgSpec, CmdResult, CommandDef, Handler, Initial, Invocation, InvokeOrigin};
use ned_core::cx::Cx;
use ned_core::event::HookErrors;
use ned_core::keymap::Binding;
use ned_core::keymap::describe::{describe_key, where_is};
use ned_core::keymap::map;
use ned_core::keymap::resolve::{LookupOpts, Outcome, lookup};
use ned_core::modal::state;
use ned_core::mode::ModeKind;
use ned_core::mode::activate;
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::Value;
use ned_display::{InputOrigin, KeySeq, parse_keys};
use ned_text::{Selection, SpanKeys, SpanPatch, SpanProps, Text};
use serde::Deserialize;
use tokio::task::LocalSet;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[derive(Deserialize)]
struct Vectors {
    case: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    #[serde(rename = "ref")]
    _reference: String,
    state: Option<String>,
    text: Option<String>,
    head: Option<usize>,
    #[serde(default)]
    spans: Vec<SpanSpec>,
    cursors: Option<usize>,
    #[serde(default)]
    minors: Vec<String>,
    #[serde(default)]
    bind: Vec<Vec<String>>,
    /// Boolean options set for the window's major mode (`keys.mode_map`).
    #[serde(default)]
    mode_options: Vec<(String, bool)>,
    prompt: Option<String>,
    expect: Vec<Vec<String>>,
    /// The major mode whose map `describe_key` and `where_is` report as off in the focused window.
    major_off: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpanSpec {
    from: usize,
    to: usize,
    keymap: Option<String>,
    local_map: Option<String>,
}

fn noop(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

const READ: &str = "t.read";

fn define(t: &TestCore, names: &BTreeSet<String>) {
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("vector commands");
            let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
            for name in names {
                if reg.editor().reg.commands.id(name).is_none() {
                    reg.command(CommandDef::anywhere(
                        name,
                        "A vector command.",
                        Handler::Sync(noop),
                    ))
                    .expect("a command");
                }
            }
            let read = ArgSpec::Text {
                prompt: Arc::from("Read: "),
                history: None,
                initial: Initial::Empty,
            };
            reg.command(CommandDef::anywhere(READ, "Read a line.", Handler::Sync(noop)).with_args([read]))
                .expect("a command");
        })
        .expect("free");
}

fn command_of(binding: &str) -> Option<&str> {
    (!matches!(binding, "undefined" | "hide") && !binding.starts_with("prefix:")).then_some(binding)
}

fn bind(t: &TestCore, rows: &[Vec<String>]) {
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("vector bindings");
            for row in rows {
                let [map_name, keys, binding, rest @ ..] = row.as_slice() else {
                    panic!("a binding row is [map, keys, binding, class?]: {row:?}");
                };
                let class = match rest.first().map(String::as_str) {
                    None | Some("base") => OwnerClass::Base,
                    Some("scheme") => OwnerClass::Scheme,
                    Some("package") => OwnerClass::Package,
                    Some("user") => OwnerClass::User,
                    Some(other) => panic!("no owner class {other}"),
                };
                let mut reg = Registrar::new(&mut *ed, unit, class);
                let binding = match binding.as_str() {
                    "undefined" => Binding::Undefined,
                    "hide" => Binding::Hide,
                    b => match b.strip_prefix("prefix:") {
                        Some(sub) => Binding::Prefix(reg.keymap(sub)),
                        None => Binding::command(b),
                    },
                };
                map::bind(&mut reg, map_name, keys, binding).expect("a binding");
            }
        })
        .expect("free");
}

/// The last mode listed has the most recent activation.
fn turn_on_minors(t: &TestCore, names: &[String]) {
    let window = t.window();
    t.core
        .update(|cx| {
            let ids: Vec<ModeId> = {
                let ed = cx.editor();
                let unit = ed.units.open("vector minors");
                let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
                names
                    .iter()
                    .map(|name| {
                        reg.mode(mode_def(name, ModeKind::Minor { global: false }, None))
                            .expect("a minor mode")
                    })
                    .collect()
            };
            let buffer = cx.editor().views[window].buffer;
            for id in ids {
                activate::set_minor(cx, buffer, id, true, HookErrors::Report).expect("on");
            }
        })
        .expect("free");
}

fn arrange(t: &TestCore, case: &Case) {
    let window = t.window();
    t.core
        .update(|cx| {
            let ed = cx.editor();
            if let Some(text) = &case.text {
                let spec = BufferSpec {
                    text: Text::from(text.as_str()),
                    ..BufferSpec::scratch("vector")
                };
                let buffer = ed.create_buffer(spec);
                ed.show_buffer(window, buffer);
            }
            let buffer = ed.views[window].buffer;
            for span in &case.spans {
                let id = |name: &Option<String>| name.as_deref().and_then(|n| ed.reg.keymaps.id(n));
                let (keymap, local_map) = (id(&span.keymap), id(&span.local_map));
                let mut keys = SpanKeys::empty();
                keys.set(SpanKeys::KEYMAP, keymap.is_some());
                keys.set(SpanKeys::LOCAL_MAP, local_map.is_some());
                let patch = SpanPatch {
                    keys,
                    props: SpanProps {
                        keymap,
                        local_map,
                        ..SpanProps::default()
                    },
                };
                let b = ed.buffers.get_mut(buffer).expect("the buffer");
                b.derived().spans.set(span.from..span.to, &patch);
            }
            let sels = &mut ed.views[window].sels;
            if let Some(head) = case.head {
                sels.set(0, Selection::at(head));
            }
            for i in 1..case.cursors.unwrap_or(1) {
                sels.add(Selection::at(4 * i));
            }
            if let Some(name) = &case.state {
                set_state(ed, buffer, name);
            }
            let major = ed.buffers.get(buffer).expect("the buffer").major;
            for (name, value) in &case.mode_options {
                let option = cx
                    .editor()
                    .reg
                    .options
                    .id(name)
                    .unwrap_or_else(|| panic!("no option {name}"));
                let request = SetRequest {
                    option,
                    scope: OptScope::Mode(major),
                    value: Some(Value::Bool(*value)),
                    source: Source::Session,
                };
                store::set_now(cx, request).expect("the option takes the value");
            }
        })
        .expect("free");
}

fn set_state(ed: &mut ned_core::Editor, buffer: ned_base::BufferId, name: &str) {
    let id = state::named(ed, name).unwrap_or_else(|| panic!("no state {name}"));
    ed.buffers.get_mut(buffer).expect("the buffer").modal.state = id;
}

fn open_prompt(t: &TestCore, state: &str) {
    let window = t.window();
    let (frame, command) = t
        .core
        .read(|r| {
            let ed = r.editor();
            (
                ed.focused_frame().expect("a frame"),
                ed.reg.commands.id(READ).expect("defined"),
            )
        })
        .expect("free");
    dispatch(
        &t.core,
        ResolvedCall {
            command,
            keys: KeySeq::Keys(Default::default()),
            origin: InvokeOrigin::Key,
            input: InputOrigin::Interactive,
            args: None,
            prefix: None,
            shift_translated: false,
            frame,
            view: window,
            press: None,
        },
    );
    let prompt = t.window();
    assert_ne!(prompt, window, "the prompt has the focus");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let buffer = ed.views[prompt].buffer;
            set_state(ed, buffer, state);
        })
        .expect("free");
}

fn resolved(core: &AsyncCx, view: ViewId, keys: &str) -> String {
    let seq = parse_keys(keys).expect("keys");
    core.read(|r| {
        let ed = r.editor();
        match lookup(r, core, view, seq.keys(), LookupOpts::default()).outcome {
            Outcome::Command(id) => ed.reg.commands.get(id).expect("a command").name.to_string(),
            Outcome::Prefix => "prefix".to_owned(),
            Outcome::Undefined => "undefined".to_owned(),
            Outcome::Unknown(_) => "unknown".to_owned(),
            Outcome::Aborted => "aborted".to_owned(),
        }
    })
    .expect("free")
}

fn major_off(core: &AsyncCx, view: ViewId) -> Option<String> {
    let keys = parse_keys("C-d").expect("keys");
    core.read(|r| {
        let ed = r.editor();
        let command = ed.reg.commands.id("edit.self_insert").expect("defined");
        let described = describe_key(r, core, view, keys.keys()).major_off;
        assert_eq!(
            where_is(r, core, view, command).major_off,
            described,
            "where-is and describe-key agree"
        );
        described.map(|mode| ed.reg.modes.get(mode).expect("a mode").name.to_string())
    })
    .expect("free")
}

fn run(case: &Case) -> Vec<String> {
    let t = TestCore::new();
    let local = LocalSet::new();
    local.block_on(&t.rt, async {
        let mut names: BTreeSet<String> = case
            .bind
            .iter()
            .filter_map(|row| row.get(2).and_then(|b| command_of(b)).map(str::to_owned))
            .collect();
        names.insert("edit.self_insert".to_owned());
        define(&t, &names);
        turn_on_minors(&t, &case.minors);
        bind(&t, &case.bind);
        arrange(&t, case);
        let origin = t.window();
        if let Some(state) = &case.prompt {
            open_prompt(&t, state);
        }
        let focused = t.window();
        let mut failures: Vec<String> = case
            .expect
            .iter()
            .filter_map(|row| {
                let [keys, want, rest @ ..] = row.as_slice() else {
                    panic!("an expectation is [keys, what, where?]: {row:?}");
                };
                let view = match rest.first().map(String::as_str) {
                    None | Some("focused") => focused,
                    Some("origin") => origin,
                    Some(other) => panic!("no window {other}"),
                };
                let got = resolved(&t.core, view, keys);
                (got != *want).then(|| format!("{}: {keys} runs {got}, not {want}", case.name))
            })
            .collect();
        let off = major_off(&t.core, focused);
        if off != case.major_off {
            failures.push(format!(
                "{}: help reports {off:?} switched off, not {:?}",
                case.name, case.major_off
            ));
        }
        failures
    })
}

#[test]
fn engine_vectors() {
    let dir = repo().join("tests/vectors/keymap/engine");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("the vector directory")
        .map(|e| e.expect("an entry").path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "vectors in {}", dir.display());
    let mut failures = Vec::new();
    let mut cases = 0;
    for file in files {
        let source = fs::read_to_string(&file).expect("a vector file");
        let vectors: Vectors =
            toml::from_str(&source).unwrap_or_else(|e| panic!("{} does not parse: {e}", file.display()));
        for case in &vectors.case {
            cases += 1;
            failures.extend(run(case));
        }
    }
    assert!(cases >= 15, "{cases} vectors");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The switch suppresses inherited keys too, but help must name the child's map.
#[test]
fn engine_mode_map_switch_covers_the_parent_chain() {
    let t = TestCore::new();
    let names = ["t.local", "t.parent", "t.global", "edit.self_insert"];
    define(&t, &names.map(str::to_owned).into_iter().collect());
    let window = t.window();
    let parent = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let parent = ed.reg.modes.id("code").expect("a built-in mode");
            let unit = ed.units.open("test mode");
            let child = Registrar::new(ed, unit, OwnerClass::Base)
                .mode(mode_def("child", ModeKind::Major, Some(parent)))
                .expect("a derived mode");
            let buffer = cx.editor().views[window].buffer;
            activate::set_major(cx, buffer, child).expect("the major mode");
            parent
        })
        .expect("free");
    let rows = [
        ["child", "<f5>", "t.local"],
        ["code", "<f6>", "t.parent"],
        ["global", "<f5>", "t.global"],
    ];
    bind(&t, &rows.map(|row| Vec::from(row.map(str::to_owned))));
    assert_eq!(resolved(&t.core, window, "<f5>"), "t.local");
    assert_eq!(resolved(&t.core, window, "<f6>"), "t.parent");
    assert_eq!(major_off(&t.core, window), None);
    t.core
        .update(|cx| {
            let request = SetRequest {
                option: cx.editor().reg.options.id("keys.mode_map").expect("the option"),
                scope: OptScope::Mode(parent),
                value: Some(Value::Bool(false)),
                source: Source::Session,
            };
            store::set_now(cx, request).expect("the option takes the value");
        })
        .expect("free");
    assert_eq!(resolved(&t.core, window, "<f5>"), "t.global");
    assert_eq!(resolved(&t.core, window, "<f6>"), "undefined");
    assert_eq!(major_off(&t.core, window).as_deref(), Some("child"));
}
