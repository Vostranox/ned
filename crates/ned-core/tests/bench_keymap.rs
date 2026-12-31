// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::hint::black_box;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::TestCore;
use ned_base::UnitId;
use ned_base::budget::bench_report;
use ned_core::AsyncCx;
use ned_core::command::args::Args;
use ned_core::command::{CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::keymap::layer::{self, LayerDef, LayerWhen};
use ned_core::keymap::resolve::{Resolution, resolve};
use ned_core::keymap::{Binding, KeyCtx, KeyScript, Predicate, map};
use ned_core::modal::state;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::{ScriptError, SourceLoc};
use ned_display::{Key, KeyOrText, parse_keys};

const RUNS: usize = 7;

const KEYS: u32 = 200_000;

/// `global-override`, the modal state, the major mode and `global` bring the total to ten.
const REGISTERED: usize = 6;

fn noop(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

/// Stands in for a Lua `when` predicate.
struct Holds;

impl KeyScript for Holds {
    fn holds(&self, _core: &AsyncCx, ctx: &KeyCtx<'_>) -> Result<bool, ScriptError> {
        Ok(black_box(ctx.state()).is_some())
    }

    fn origin(&self) -> SourceLoc {
        SourceLoc {
            file: Arc::from("bench.lua"),
            line: 1,
        }
    }
}

fn key(s: &str) -> Key {
    parse_keys(s).expect("a key").keys()[0]
}

fn median(mut run: impl FnMut() -> Duration) -> Duration {
    let mut times: Vec<Duration> = (0..RUNS).map(|_| run()).collect();
    times.sort();
    times[RUNS / 2]
}

fn ten_layers(reg: &mut Registrar<'_>) {
    for name in ["b.global", "b.prefixed", "b.self_insert", "b.newline", "b.layer"] {
        reg.command(CommandDef::anywhere(
            name,
            "A bench command.",
            Handler::Sync(noop),
        ))
        .expect("a command");
    }
    let scripted = Predicate::Script(Rc::new(Holds));
    let global = Binding::when(Binding::command("b.global"), scripted.clone());
    map::bind(reg, "global", "C-c g", global).expect("a binding");
    map::bind(reg, "global", "C-x C-f", Binding::command("b.prefixed")).expect("a binding");
    map::bind(reg, "global", "[printable]", Binding::command("b.self_insert")).expect("a binding");
    map::bind(reg, "global", "RET", Binding::command("b.newline")).expect("a binding");
    map::bind(reg, "normal", "<remap> <b.self_insert>", Binding::Undefined).expect("a binding");
    for i in 0..REGISTERED {
        let name = format!("bench:{i}");
        let parent = format!("bench-parent:{i}");
        for c in ('a'..='t').map(|c| format!("M-{c}")) {
            map::bind(reg, &name, &format!("C-{i} {c}"), Binding::command("b.layer")).expect("a binding");
            map::bind(reg, &parent, &format!("s-{c}"), Binding::command("b.layer")).expect("a binding");
        }
        map::bind(reg, &name, "<remap> <b.layer>", Binding::command("b.layer")).expect("a binding");
        let parent = reg.keymap(&parent);
        map::define(reg, &name, None, Some(&[parent])).expect("a parent");
        let keymap = reg.keymap(&name);
        let def = LayerDef {
            name: Arc::from(name.as_str()),
            priority: 700 + i32::try_from(i).expect("few layers"),
            keymap,
            when: if i == 0 {
                LayerWhen::When(scripted.clone())
            } else {
                LayerWhen::Always
            },
            owner: UnitId::default(),
            registered: 0,
        };
        layer::register(reg, def).expect("a layer");
    }
}

#[test]
#[ignore = "bench: cargo xtask bench --report B25"]
fn b25_key_resolution() {
    let t = TestCore::new();
    let view = t.window();
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("bench");
            ten_layers(&mut Registrar::new(ed, unit, OwnerClass::User));
            let normal = state::named(ed, "normal").expect("normal");
            let buffer = ed.views[view].buffer;
            ed.buffers.get_mut(buffer).expect("scratch").modal.state = normal;
        })
        .expect("free");
    let (c_c, c_x) = (key("C-c"), key("C-x"));
    let cases: [(&[Key], KeyOrText); 4] = [
        (&[c_c], KeyOrText::Chord(key("g"))),
        (&[c_x], KeyOrText::Chord(key("C-f"))),
        (&[], KeyOrText::Text("k".into())),
        (&[], KeyOrText::Chord(key("RET"))),
    ];
    let layers = t
        .core
        .read(|r| ned_core::keymap::resolve::layers(r, &t.core, view).len())
        .expect("free");
    assert_eq!(layers, REGISTERED + 4, "ten layers");
    let took = median(|| {
        t.core
            .read(|r| {
                let start = Instant::now();
                let mut commands = 0_u32;
                for i in 0..KEYS {
                    let (pending, input) = &cases[i as usize % cases.len()];
                    let found = resolve(r, &t.core, black_box(view), black_box(pending), black_box(input));
                    commands += u32::from(matches!(found, Resolution::Command { .. }));
                }
                assert_eq!(commands, KEYS / 4 * 3, "three of the four keys run a command");
                start.elapsed()
            })
            .expect("free")
    });
    bench_report(
        "B25",
        "key_resolution",
        took.as_secs_f64() * 1e6 / f64::from(KEYS),
        "us",
    );
}
