// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check caller identity against synthetic process trees and live `ned call initialize` requests.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use ned_api::methods::from_json;
use ned_api::server::identity::{self, Grant, Roles};
use ned_api::server::policy::CallerClass;
use ned_app::headless::ext::api;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{SessionId, TermId, WireId};
use ned_core::value::Value;
use serde_json::json;

const NED: &str = env!("CARGO_BIN_EXE_ned");

const NED_PID: u32 = 100;

/// Set bit 32 for an odd slot version.
fn id<I: WireId>(n: u64) -> I {
    I::from_wire((1 << 32) | n).expect("a valid wire id")
}

/// Parent pairs are (child, parent).
struct Tree {
    name: &'static str,
    parents: &'static [(u32, u32)],
    peer: u32,
    agents: &'static [(u32, u64)],
    terminals: &'static [(u32, u64)],
}

const TREES: &[Tree] = &[
    Tree {
        name: "a shell outside ned",
        parents: &[(500, 400), (400, 1)],
        peer: 500,
        agents: &[],
        terminals: &[],
    },
    Tree {
        name: "ned's own process",
        parents: &[(100, 50)],
        peer: 100,
        agents: &[],
        terminals: &[],
    },
    Tree {
        name: "git's ned-edit, started by ned",
        parents: &[(300, 200), (200, 100), (100, 50)],
        peer: 300,
        agents: &[],
        terminals: &[],
    },
    Tree {
        name: "a command typed in a ned terminal",
        parents: &[(310, 210), (210, 100), (100, 50)],
        peer: 310,
        agents: &[],
        terminals: &[(210, 1)],
    },
    Tree {
        name: "an agent's tool in a ned terminal",
        parents: &[(330, 320), (320, 220), (220, 210), (210, 100)],
        peer: 330,
        agents: &[(220, 7)],
        terminals: &[(210, 1)],
    },
    Tree {
        name: "an agent ned did not start",
        parents: &[(340, 230), (230, 1)],
        peer: 340,
        agents: &[(230, 8)],
        terminals: &[],
    },
    Tree {
        name: "git run by an agent in a ned terminal",
        parents: &[(360, 350), (350, 220), (220, 210), (210, 100)],
        peer: 360,
        agents: &[(220, 7)],
        terminals: &[(210, 1)],
    },
];

/// A deep chain never reaching ned: the walk stops at 64 levels.
fn deep(pid: u32) -> Option<u32> {
    (pid > 1000).then(|| pid - 1)
}

fn table() -> String {
    let mut out = String::new();
    for tree in TREES {
        let roles = Roles::default();
        for (pid, session) in tree.agents {
            roles.register_agent(*pid, id::<SessionId>(*session));
        }
        for (pid, term) in tree.terminals {
            roles.register_terminal(*pid, id::<TermId>(*term));
        }
        let parent = |pid: u32| tree.parents.iter().find(|(c, _)| *c == pid).map(|(_, p)| *p);
        let found = roles.identify(Some(tree.peer), NED_PID, parent);
        let _ = write!(out, "{}: {:?} -> {}", tree.name, found.chain, found.class.name());
        if let Some(session) = found.session {
            let _ = write!(out, " session {}", session.to_wire() & 0xffff_ffff);
        }
        if let Some(term) = found.terminal {
            let _ = write!(out, " terminal {}", term.to_wire() & 0xffff_ffff);
        }
        out.push('\n');
    }
    let found = Roles::default().identify(Some(5000), NED_PID, deep);
    let _ = writeln!(
        out,
        "a chain deeper than the walk: {} levels -> {}",
        found.chain.len(),
        found.class.name()
    );
    out
}

fn live_class(h: &mut Harness, opts: serde_json::Value) -> String {
    let argv = Value::List(
        [NED, "call", "initialize"]
            .iter()
            .map(|a| Value::Str(Arc::from(*a)))
            .collect(),
    );
    let n = api::call(h, "spawn", vec![argv, from_json(&opts)]).expect("ned starts");
    let done = api::call(h, "wait_process", vec![n, Value::Int(20_000)]).expect("ned ends");
    let Value::Map(done) = done else {
        panic!("a finished process");
    };
    assert!(matches!(done.get("code"), Some(Value::Int(0))), "{done:?}");
    let stdout = done.get("stdout").and_then(Value::as_str).unwrap_or_default();
    let init: serde_json::Value = serde_json::from_str(stdout).unwrap_or_else(|_| panic!("JSON: {done:?}"));
    init["caller"]["class"]
        .as_str()
        .expect("a caller class")
        .to_owned()
}

fn token(h: &mut Harness, class: CallerClass) -> String {
    h.update(|cx| {
        identity::roles(cx.editor())
            .expect("the roles")
            .issue_token(Grant { class, session: None })
            .expect("a token")
    })
}

fn live() -> String {
    let mut h = Harness::new(HarnessOpts {
        services: api::services(),
        ..HarnessOpts::default()
    })
    .expect("the harness starts");
    api::call(&mut h, "start", Vec::new()).expect("the server starts");
    let job_token = token(&mut h, CallerClass::Job);
    let user_token = token(&mut h, CallerClass::User);
    let cases = [
        ("live: a child of the editor", json!({})),
        ("live: a terminal's shell", json!({ "as": "terminal" })),
        ("live: an agent", json!({ "as": "agent" })),
        (
            "live: an agent with a job's token",
            json!({ "as": "agent", "env": { "NED_TOKEN": job_token } }),
        ),
        (
            "live: an agent with a user's token",
            json!({ "as": "agent", "env": { "NED_TOKEN": user_token } }),
        ),
        (
            "live: a terminal's shell with a job's token",
            json!({ "as": "terminal", "env": { "NED_TOKEN": job_token } }),
        ),
    ];
    let mut out = String::new();
    for (name, opts) in cases {
        let class = live_class(&mut h, opts);
        let _ = writeln!(out, "{name} -> {class}");
    }
    out
}

#[test]
fn callers_are_identified_by_their_ancestry_and_narrowed_by_tokens() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/api-identity.txt");
    let found = format!("{}{}", table(), live());
    if std::env::var_os("NED_BLESS").is_some() {
        fs::write(&path, &found).expect("the golden is written");
        return;
    }
    let expected = fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(found, expected, "bless a deliberate change with NED_BLESS=1");
}
