// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! These tests skip when `ned-test-acp` is missing. The harness runs it as the Codex adapter.

#![allow(dead_code, reason = "each test program uses a part of it")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_agents::hub;
use ned_agents::session::{AgentSession, AgentState, Surface};
use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, CancelToken, SessionId};
use ned_core::session::{doc::SessionDoc, record, restore};
use ned_core::value::Value;
use ned_lua::Vm;
use ned_proc::Owner;
use ned_term::manager::{self, TermKind, TermSpec};
use serde_json::Value as Json;

pub const LIMIT: Duration = Duration::from_secs(20);

pub fn fake() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NED_TEST_ACP") {
        return Some(PathBuf::from(path));
    }
    let exe = std::env::current_exe().ok()?;
    let name = format!("ned-test-acp{}", std::env::consts::EXE_SUFFIX);
    exe.ancestors()
        .skip(1)
        .take(2)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
}

pub fn harness(args: &[&str]) -> Option<Harness> {
    harness_with(args, HarnessOpts::default())
}

pub fn harness_with(args: &[&str], opts: HarnessOpts) -> Option<Harness> {
    let Some(fake) = fake() else {
        eprintln!("skipped: ned-test-acp is not built (cargo build -p ned-acp --bin ned-test-acp)");
        return None;
    };
    let mut h = Harness::new(HarnessOpts {
        services: opts.services.or(ext::services("integration")),
        ..opts
    })
    .expect("a harness");
    lua(
        &mut h,
        "ned.opt.agents.default = 'codex'
         ned.opt.agents.choose = false",
    );
    set_adapter(&mut h, &fake, args);
    Some(h)
}

pub fn set_adapter(h: &mut Harness, fake: &Path, args: &[&str]) {
    let args: Vec<String> = args.iter().map(|arg| quoted(arg)).collect();
    lua(
        h,
        &format!(
            "ned.opt.agents.acp_adapters = {{ codex = {{ command = {}, args = {{ {} }}, label = 'Codex' }} }}",
            quoted(&fake.to_string_lossy()),
            args.join(", ")
        ),
    );
}

pub fn quoted(text: &str) -> String {
    format!("[==[{text}]==]")
}

pub fn lua(h: &mut Harness, source: &str) -> Value {
    let source = source.to_owned();
    h.run("acp.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "acp.lua", &source).expect("the Lua ran")
    })
    .expect("the evaluation ran")
}

pub fn run(h: &mut Harness, command: &str) {
    h.keys("M-x");
    h.type_text(command);
    h.keys("RET");
}

pub fn open_file(h: &mut Harness, file: &str) -> BufferId {
    let path = h.path(file);
    let view = h
        .update(|cx| {
            let ed = cx.editor();
            ed.focused_view(ed.focused_frame()?)
        })
        .expect("a window");
    h.run("visit", move |core| async move {
        ned_core::files::visit::find(&core, view, &path, &CancelToken::detached()).await
    })
    .expect("visited")
    .expect("the file loads")
}

pub fn select_region(h: &mut Harness, start: usize, end: usize) {
    lua(
        h,
        &format!(
            "ned.window.current():set_selections({{ {{ mark = {start}, head = {end} }} }}, {{ region = 'active' }})"
        ),
    );
}

pub fn read_question(h: &mut Harness) -> &mut Harness {
    h.advance(ned_core::prompt::choice::REST)
}

pub fn answer_permission(h: &mut Harness, command: &str) {
    run(read_question(h), command);
}

/// The harness loads the base keys but skips the startup step that activates the scheme.
pub fn use_scheme(h: &mut Harness, scheme: &str) {
    lua(h, &format!("ned.opt.keys.scheme = '{scheme}'"));
    let reports = h
        .run(
            "scheme",
            |core| async move { ned_lua::unit::run_scheme(&core, false) },
        )
        .expect("the scheme ran");
    for report in reports {
        assert!(report.ok(), "{}", report.lines().join("\n"));
    }
    h.settle();
}

pub fn acp(h: &Harness) -> Option<AgentSession> {
    h.core()
        .read(|r| {
            hub::sessions(r.editor())
                .into_iter()
                .find(|s| matches!(s.surface, Surface::Acp(_)))
        })
        .ok()
        .flatten()
}

pub fn wait(h: &mut Harness, what: &str, ready: impl Fn(&Harness) -> bool) {
    if h.wait_for(ready, LIMIT).is_err() {
        panic!(
            "never {what}:\n{}\nMessages:\n{}",
            h.screen(),
            h.buffer("Messages")
        );
    }
}

pub fn wait_state(h: &mut Harness, state: AgentState) -> AgentSession {
    wait(h, &format!("{state:?}"), |h| {
        acp(h).is_some_and(|s| s.state == state)
    });
    acp(h).expect("the session")
}

pub fn api_prompt(h: &mut Harness, id: SessionId, text: String) {
    let (sent, received) = std::sync::mpsc::channel();
    h.run("prompt", move |core| async move {
        sent.send(ned_agents::api::prompt(&core, id, &text, None).await)
            .expect("heard");
    });
    wait(h, "prompt delivered", |_| match received.try_recv() {
        Ok(Ok(_)) => true,
        Ok(Err(err)) => panic!("prompt failed: {err:?}"),
        Err(std::sync::mpsc::TryRecvError::Empty) => false,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("prompt task stopped"),
    });
}

pub fn answer_trust(h: &mut Harness, answer: &str) {
    wait(h, "asked about the folder", |h| {
        h.screen().contains("Let Codex and other ACP agents")
    });
    h.advance(Duration::from_millis(500))
        .keys(if answer == "y" { "M-y" } else { answer });
}

pub fn start(h: &mut Harness) -> AgentSession {
    run(h, "agents.new_here");
    answer_trust(h, "y");
    wait_state(h, AgentState::Idle)
}

pub fn thread_text(h: &mut Harness, b: BufferId) -> String {
    let name = h
        .update(|cx| cx.editor().buffers.get(b).map(|b| b.name().to_string()))
        .expect("the thread buffer");
    h.buffer(&name)
}

pub fn jobs_of(h: &Harness, session: &AgentSession) -> Vec<(String, Option<u32>)> {
    h.core()
        .services()
        .jobs
        .list()
        .into_iter()
        .filter(|job| job.owner == Owner::Session(session.id))
        .map(|job| (job.label, job.pid))
        .collect()
}

pub fn said(h: &Harness, text: &str) -> bool {
    h.buffer("Messages").contains(text)
}

pub fn login_terminal(h: &Harness) -> Option<(BufferId, TermSpec)> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            ed.buffers.iter().find_map(|(b, _)| {
                let spec = manager::launch_spec(ed, b)?;
                (spec.kind == TermKind::Login).then(|| (b, spec.clone()))
            })
        })
        .ok()
        .flatten()
}

pub fn thread_of(session: &AgentSession) -> BufferId {
    let Surface::Acp(b) = session.surface else {
        panic!("{:?}", session.surface)
    };
    b
}

pub fn capture(h: &Harness) -> SessionDoc {
    h.core()
        .read(|r| record::capture(r.editor()).doc)
        .expect("capture")
}

pub fn restore_doc(h: &mut Harness, doc: &SessionDoc) {
    let saved = doc.clone();
    h.run("restore", move |core| async move {
        restore::restore(&core, &saved).await.expect("restored");
    })
    .expect("restore");
}

/// The first record describes the launch. The rest are messages from ned.
pub fn recorded(file: &Path) -> Vec<Json> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
