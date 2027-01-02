// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The fake agent runs through the job service so tests exercise pipe limits and process cleanup.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_client_protocol_schema::v1::{
    AuthMethodId, ContentBlock, Implementation, PermissionOptionId, ReadTextFileRequest,
    ReadTextFileResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use futures_util::future::BoxFuture;
use ned_acp::client::{AcpClient, ClientCaps, PermissionAsk, PermissionKey, Withdrawn};
use ned_acp::conn::{AuthChoice, Command, ConnConfig, DELTA_LIMITS, Delta, Deltas, EndReason, TurnEnd};
use ned_acp::decode::{Item, Role, Stop};
use ned_acp::process::{self, Adapter, AdapterSpec};
use ned_acp::thread::{self, Block, Entry, Mirror};
use ned_base::{BatchReader, CancelToken, CpuPool, ErrorKind, PoolConfig, batch_reader};
use ned_platform::test_tools::Scratch;
use ned_proc::{Capture, ChildContext, EnvPolicy, JobIo, JobSpec, Jobs, KillPolicy, Owner, Session};
use ned_rpc::{CloseReason, Offload, RpcError};
use parking_lot::Mutex;
use rustc_hash::FxHashSet;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Recorder {
    asks: Mutex<Vec<PermissionAsk>>,
    withdrawn: Mutex<Vec<(PermissionKey, Withdrawn)>>,
    reads: Mutex<Vec<ReadTextFileRequest>>,
}

impl AcpClient for Recorder {
    fn permission(&self, ask: PermissionAsk) {
        self.asks.lock().push(ask);
    }

    fn permission_withdrawn(&self, key: &PermissionKey, why: Withdrawn) {
        self.withdrawn.lock().push((key.clone(), why));
    }

    fn read_text_file(
        &self,
        request: ReadTextFileRequest,
    ) -> BoxFuture<'static, Result<ReadTextFileResponse, RpcError>> {
        self.reads.lock().push(request.clone());
        Box::pin(async move {
            std::fs::read_to_string(&request.path)
                .map(ReadTextFileResponse::new)
                .map_err(|error| RpcError::new(ErrorKind::NotFound, error.to_string()))
        })
    }

    fn write_text_file(
        &self,
        request: WriteTextFileRequest,
        _: CancelToken,
    ) -> BoxFuture<'static, Result<WriteTextFileResponse, RpcError>> {
        Box::pin(async move {
            std::fs::write(&request.path, request.content)
                .map(|()| WriteTextFileResponse::new())
                .map_err(|error| RpcError::new(ErrorKind::Io, error.to_string()))
        })
    }
}

struct Fixture {
    rt: Runtime,
    jobs: Jobs,
    scratch: Scratch,
    client: Arc<Recorder>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        let jobs = Jobs::start(rt.handle().clone(), Arc::new(EnvPolicy::from_process())).expect("jobs");
        Self {
            rt,
            jobs,
            scratch: Scratch::new(&format!("acp-{name}")).expect("a scratch directory"),
            client: Arc::default(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.join(name)
    }

    fn start(&self, args: &[&str]) -> Agent<'_> {
        self.start_program(env!("CARGO_BIN_EXE_ned-test-acp").into(), args, Offload::inline())
    }

    fn start_program(&self, program: OsString, args: &[&str], offload: Offload) -> Agent<'_> {
        let spec = AdapterSpec {
            program,
            args: args.iter().map(OsString::from).collect(),
            env: Vec::new(),
            cwd: self.scratch.to_path_buf(),
            label: "acp test".into(),
            owner: Owner::Feature("acp-test"),
        };
        let caps = ClientCaps {
            read_text_file: true,
            write_text_file: true,
            terminal_auth: true,
            plan: true,
            boolean_options: true,
            form_elicitation: false,
            terminal_output: true,
        };
        let config = ConnConfig::new(
            "test",
            Implementation::new("ned", "0.0.0"),
            self.scratch.to_path_buf(),
        )
        .with_caps(caps)
        .with_offload(offload);
        let (sink, deltas) = batch_reader(DELTA_LIMITS);
        let client: Arc<dyn AcpClient> = self.client.clone();
        let adapter = process::spawn(&self.jobs, self.rt.handle(), &spec, config, client, sink);
        Agent {
            fixture: self,
            adapter,
            deltas,
            seen: Vec::new(),
            ended: false,
        }
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        self.rt
            .block_on(async { tokio::time::timeout(PATIENCE, f).await.expect("in time") })
    }

    fn asks(&self, count: usize) -> Vec<PermissionAsk> {
        eventually(|| self.client.asks.lock().len() >= count);
        self.client.asks.lock().clone()
    }

    fn withdrawn(&self, count: usize) -> Vec<(PermissionKey, Withdrawn)> {
        eventually(|| self.client.withdrawn.lock().len() >= count);
        self.client.withdrawn.lock().clone()
    }
}

fn eventually(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "not in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Agent<'f> {
    fixture: &'f Fixture,
    adapter: Adapter,
    deltas: BatchReader<Deltas>,
    seen: Vec<Delta>,
    ended: bool,
}

impl Agent<'_> {
    fn until(&mut self, test: impl Fn(&Delta) -> bool) -> Delta {
        loop {
            if let Some(found) = self.seen.iter().position(&test) {
                return self.seen.remove(found);
            }
            let batch = self.fixture.block_on(self.deltas.recv());
            self.seen.extend(batch.expect("the delta before the end"));
        }
    }

    fn ready(&mut self) {
        self.until(|delta| matches!(delta, Delta::Ready(_)));
    }

    fn end(&mut self) -> EndReason {
        let Delta::Ended(reason) = self.until(|delta| matches!(delta, Delta::Ended(_))) else {
            unreachable!()
        };
        self.ended = true;
        reason
    }

    fn send(&self, command: Command) {
        self.adapter
            .handle()
            .send(command)
            .expect("the connection takes the command");
    }

    fn prompt_only(&self, text: &str) {
        self.send(Command::Prompt {
            blocks: vec![ContentBlock::from(text)],
            label: text.into(),
        });
    }

    fn prompt(&mut self, text: &str) -> TurnEnd {
        self.prompt_only(text);
        self.turn_end()
    }

    fn turn_end(&mut self) -> TurnEnd {
        let Delta::TurnEnded(end) = self.until(|delta| matches!(delta, Delta::TurnEnded(_))) else {
            unreachable!()
        };
        end
    }

    fn entries(&self) -> Vec<Entry> {
        let mut mirror = Mirror::new();
        for delta in &self.seen {
            if let Delta::Thread(delta) = delta {
                mirror.apply(delta);
            }
        }
        mirror.entries().map(|(_, entry)| entry.clone()).collect()
    }

    fn agent_text(&self) -> String {
        self.entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::Message(message) if message.role == Role::Agent => Some(text_of(&message.blocks)),
                _ => None,
            })
            .collect()
    }

    fn close(mut self) {
        if !self.ended {
            self.send(Command::Close);
            self.end();
        }
        let job = self.adapter.job().clone();
        self.fixture.block_on(job.exited());
    }
}

fn text_of(blocks: &[Block]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            Block::Text(text) => text.clone(),
            Block::Content(_) => "[content]".into(),
            Block::Unsupported(kind) => format!("[{kind}]"),
        })
        .collect()
}

fn recorded(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("the record")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[test]
fn the_start_and_its_environment_reach_the_agent() {
    let fixture = Fixture::new("start");
    let record = fixture.path("record.jsonl");
    let mut agent = fixture.start(&["--record", record.to_str().expect("a UTF-8 path")]);
    let Delta::Started(started) = agent.until(|delta| matches!(delta, Delta::Started(_))) else {
        unreachable!()
    };
    assert_eq!(
        started.agent.map(|info| info.name).as_deref(),
        Some("ned-test-acp")
    );
    agent.ready();
    agent.close();
    let lines = recorded(&record);
    let env = &lines[0]["env"];
    assert!(
        env["INSIDE_NED"]
            .as_str()
            .is_some_and(|inside| inside.ends_with(",job")),
        "{env}"
    );
    assert_eq!(env["TERM"], "dumb");
    assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
    let cwd = PathBuf::from(lines[0]["cwd"].as_str().expect("a cwd"));
    assert_eq!(
        cwd.canonicalize().expect("the cwd exists"),
        fixture.scratch.canonicalize().expect("the scratch exists")
    );
    let initialize = &lines[1];
    assert_eq!(initialize["method"], "initialize");
    assert_eq!(initialize["params"]["protocolVersion"], 1);
    assert_eq!(initialize["params"]["clientInfo"]["name"], "ned");
    assert_eq!(
        initialize["params"]["clientCapabilities"]["_meta"]["terminal_output"],
        true
    );
    let new = &lines[2];
    assert_eq!(new["method"], "session/new");
    assert!(Path::new(new["params"]["cwd"].as_str().expect("a cwd")).is_absolute());
    assert!(
        lines.iter().any(|line| line["method"] == "session/close"),
        "closing ends the session first"
    );
}

#[test]
fn a_process_that_exits_before_initialize_says_how_with_its_stderr() {
    let fixture = Fixture::new("early-exit");
    let mut agent = fixture.start(&["--scenario", "exit-before-init"]);
    let EndReason::Exited(exit) = agent.end() else {
        panic!("{:?}", agent.seen)
    };
    assert_eq!(exit.status, "exited with code 3");
    assert_eq!(exit.stderr, ["fake: starting", "fake: broken before initialize"]);
    let shown = EndReason::Exited(exit).to_string();
    assert!(shown.starts_with("the agent exited with code 3\n"), "{shown}");
    agent.close();
}

#[test]
fn a_missing_program_cannot_start() {
    let fixture = Fixture::new("missing");
    let mut agent = fixture.start_program(fixture.path("no-such-agent").into(), &[], Offload::inline());
    let EndReason::Exited(exit) = agent.end() else {
        panic!("{:?}", agent.seen)
    };
    assert!(exit.status.starts_with("could not start"), "{}", exit.status);
}

#[test]
fn another_protocol_version_is_refused() {
    let fixture = Fixture::new("version");
    let mut agent = fixture.start(&["--scenario", "wrong-version"]);
    assert_eq!(
        agent.end(),
        EndReason::Refused("the agent speaks ACP version 2; ned speaks version 1".into())
    );
    agent.close();
}

#[test]
fn first_answers_keep_the_login_method_and_the_reason() {
    let fixture = Fixture::new("handshakes");
    for (name, method, reason) in [
        ("copilot", "copilot-login", "Authentication required"),
        ("gemini", "oauth-personal", "Gemini API key is missing"),
        ("cline", "cline", "Call authenticate"),
        ("qwen", "openai", "Use /auth"),
        ("claude", "claude-ai-login", "Authentication required"),
    ] {
        let mut agent = fixture.start(&["--handshake", name]);
        let Delta::Started(start) = agent.until(|d| matches!(d, Delta::Started(_))) else {
            unreachable!()
        };
        assert!(start.capabilities.load_session);
        assert_eq!(
            start.capabilities.prompt_capabilities.embedded_context,
            name != "cline"
        );
        let Delta::AuthRequired { message, choices } =
            agent.until(|d| matches!(d, Delta::AuthRequired { .. }))
        else {
            unreachable!()
        };
        assert!(message.contains(reason), "{name}: {message}");
        match name {
            "claude" => {
                assert_eq!(choices.len(), 2);
                let methods = [(method, "--claudeai"), ("console-login", "--console")];
                for (choice, (method, flag)) in choices.iter().zip(methods) {
                    let AuthChoice::Terminal {
                        id,
                        args,
                        append: true,
                        ..
                    } = choice
                    else {
                        panic!("{choice:?}")
                    };
                    assert_eq!(&*id.0, method);
                    assert_eq!(*args, ["--cli", "auth", "login", flag]);
                }
            }
            "qwen" => assert!(
                matches!(&choices[..], [AuthChoice::Terminal { args, append: false, .. }] if *args == ["--auth-type=openai"])
            ),
            _ => {
                let Some(AuthChoice::Agent { id, .. }) = choices.first() else {
                    panic!("{name}: {choices:?}")
                };
                assert_eq!(&*id.0, method);
                agent.send(Command::Authenticate(id.clone()));
                agent.ready();
                assert_eq!(agent.prompt("hi"), TurnEnd::Stopped(Stop::EndTurn));
            }
        }
        agent.close();
    }
}

#[test]
fn claude_with_subscription_login_hidden_reports_the_reason_without_login_methods() {
    let fixture = Fixture::new("claude-api");
    let mut agent = fixture.start(&["--handshake", "claude", "--hide-claude-auth"]);
    let Delta::AuthRequired { message, choices } = agent.until(|d| matches!(d, Delta::AuthRequired { .. }))
    else {
        unreachable!()
    };
    assert!(choices.is_empty(), "{choices:?}");
    assert_eq!(
        message,
        "Authentication required: Sign in with an API key or a Console account to use this integration."
    );
    agent.close();
}

#[test]
fn a_service_error_keeps_the_agents_explanation() {
    let fixture = Fixture::new("service");
    for name in ["opencode", "kilo"] {
        let mut agent = fixture.start(&["--handshake", name]);
        assert!(
            agent.end().to_string().contains("OpenCode service failure"),
            "{name}"
        );
        agent.close();
    }
}

#[test]
fn an_agent_login_creates_the_session() {
    let fixture = Fixture::new("agent-login");
    let mut agent = fixture.start(&["--scenario", "slow-auth", "--delay-ms", "300"]);
    let Delta::AuthRequired { choices, .. } =
        agent.until(|delta| matches!(delta, Delta::AuthRequired { .. }))
    else {
        unreachable!()
    };
    assert!(matches!(&choices[..], [AuthChoice::Agent { id, .. }] if id.0.as_ref() == "fake-login"));
    agent.send(Command::Authenticate(AuthMethodId::new("fake-login")));
    agent.ready();
    assert_eq!(agent.prompt("hi"), TurnEnd::Stopped(Stop::EndTurn));
    assert_eq!(agent.agent_text(), "You said: hi");
    agent.close();
}

#[test]
fn a_terminal_login_is_reported_with_its_arguments_and_a_new_start_then_works() {
    let fixture = Fixture::new("terminal-login");
    let marker = fixture.path("logged-in");
    let marker_arg = marker.to_str().expect("a UTF-8 path");
    let args = ["--scenario", "auth-required", "--marker", marker_arg];
    let mut agent = fixture.start(&args);
    let Delta::AuthRequired { choices, .. } =
        agent.until(|delta| matches!(delta, Delta::AuthRequired { .. }))
    else {
        unreachable!()
    };
    let [AuthChoice::Terminal { args: login, .. }] = &choices[..] else {
        panic!("{choices:?}")
    };
    assert_eq!(*login, ["--login", marker_arg], "each argument apart");
    agent.close();
    let login = JobSpec {
        program: env!("CARGO_BIN_EXE_ned-test-acp").into(),
        args: login.iter().map(OsString::from).collect(),
        cwd: fixture.scratch.to_path_buf(),
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: 1024 },
            stderr: Capture::Collect { limit: 1024 },
        },
        input: None,
        label: "login".into(),
        session: Session::Group,
        owner: Owner::Feature("acp-test"),
        kill: KillPolicy::server(Duration::from_secs(1)),
        cancel: ned_base::CancelToken::detached(),
        query_on_exit: false,
    };
    let finished = fixture.block_on(fixture.jobs.run(login)).expect("the login runs");
    assert!(finished.exit.success());
    let mut again = fixture.start(&args);
    again.ready();
    again.close();
}

#[test]
fn codex_replays_a_turn_with_a_permission_and_terminal_output() {
    let fixture = Fixture::new("codex");
    let mut agent = fixture.start(&["--scenario", "codex"]);
    agent.ready();
    agent.prompt_only("Write a note and list the files.");
    let ask = &fixture.asks(1)[0];
    assert_eq!(ask.call.title, "echo hi > notes.txt");
    assert_eq!(ask.request.options[2].id, PermissionOptionId::new("cancel"));
    agent
        .adapter
        .handle()
        .answer(&ask.key, &PermissionOptionId::new("allow_once"))
        .expect("asked");
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::EndTurn));
    assert_eq!(agent.agent_text(), "Created notes.txt.");
    let entries = agent.entries();
    let [
        Entry::Message(_),
        Entry::ToolCall(write),
        Entry::ToolCall(list),
        Entry::Message(_),
    ] = entries.as_slice()
    else {
        panic!("{entries:?}");
    };
    assert_eq!(write.status, thread::CallStatus::Completed);
    assert_eq!(list.terminal_output, "notes.txt\n");
    assert_eq!(list.terminal_exit.as_ref().and_then(|exit| exit.code), Some(0));
    let mut info = agent.seen.iter().filter_map(|delta| match delta {
        Delta::Info(info) => Some(info),
        _ => None,
    });
    let title = info.next().expect("the session title").title.value();
    assert_eq!(title.map(String::as_str), Some("Write a note"));
    assert!(info.next().is_none(), "thread status must not clear the title");
    let seen = |test: fn(&Delta) -> bool| agent.seen.iter().any(test);
    assert!(seen(|d| matches!(d, Delta::Usage(_))));
    assert!(seen(|d| matches!(d, Delta::Commands(c) if c.len() == 1)));
    assert!(seen(|d| matches!(d, Delta::ConfigOptions(c) if c.len() == 1)));
    let log = agent.adapter.handle().log().after(0);
    assert!(
        log.iter().all(|entry| !entry.text.starts_with("skipped")),
        "{log:?}"
    );
    agent.close();
}

#[test]
fn turns_stream_into_the_thread() {
    let fixture = Fixture::new("turns");
    let mut agent = fixture.start(&[]);
    agent.ready();
    assert_eq!(agent.prompt("/script text"), TurnEnd::Stopped(Stop::EndTurn));
    assert_eq!(agent.agent_text(), "Hello, world");
    agent.prompt("/script prompt-echo");
    let users: Vec<_> = agent
        .entries()
        .into_iter()
        .filter(|entry| matches!(entry, Entry::Message(message) if message.role == Role::User))
        .collect();
    assert_eq!(users.len(), 2, "the two prompts, without the echo: {users:?}");
    agent.prompt("/script tool");
    let call = agent
        .entries()
        .into_iter()
        .find_map(|entry| match entry {
            Entry::ToolCall(call) => Some(call),
            _ => None,
        })
        .expect("the tool call");
    assert_eq!(call.status, thread::CallStatus::Completed);
    assert_eq!(call.content.len(), 2);
    assert_eq!(call.locations.len(), 1);
    agent.prompt("/script terminal-output");
    let shell = agent.entries().into_iter().rev().find_map(|entry| match entry {
        Entry::ToolCall(call) => Some(call),
        _ => None,
    });
    assert_eq!(
        shell.map(|call| call.terminal_output).as_deref(),
        Some("line 1\nline 2\n")
    );
    agent.prompt("/script plan");
    let plans = agent
        .entries()
        .into_iter()
        .filter(|entry| matches!(entry, Entry::Plan(_)))
        .count();
    assert_eq!(plans, 2, "the plan and p2; p1 was removed");
    agent.prompt("/script usage");
    let usage = agent.until(|delta| matches!(delta, Delta::Usage(_)));
    assert!(matches!(usage, Delta::Usage(usage) if usage.used == 1200));
    agent.close();
}

#[test]
fn cancel_answers_the_open_question_cancelled() {
    let fixture = Fixture::new("cancel-question");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script permission-then-cancel");
    fixture.asks(1);
    agent.send(Command::Cancel);
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::Cancelled));
    assert_eq!(fixture.withdrawn(1)[0].1, Withdrawn::TurnCancelled);
    assert!(
        agent.agent_text().contains("request 1: cancelled"),
        "{}",
        agent.agent_text()
    );
    let cancelled = agent
        .entries()
        .into_iter()
        .any(|entry| matches!(entry, Entry::ToolCall(call) if call.status == thread::CallStatus::Cancelled));
    assert!(cancelled, "the open call is marked cancelled");
    agent.close();
}

#[test]
fn late_updates_count_until_the_answer() {
    let fixture = Fixture::new("ignore-cancel");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script ignore-cancel");
    agent.send(Command::Cancel);
    assert_eq!(
        agent.turn_end(),
        TurnEnd::Stopped(Stop::EndTurn),
        "the agent answers as it likes"
    );
    assert_eq!(agent.agent_text(), "working still going and done");
    agent.seen.clear();
    agent.prompt_only("/script cancel-ok");
    agent.send(Command::Cancel);
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::Cancelled));
    agent.close();
}

#[test]
fn a_question_the_agent_withdraws_is_withdrawn() {
    let fixture = Fixture::new("cancel-request");
    let mut agent = fixture.start(&[]);
    agent.ready();
    assert_eq!(
        agent.prompt("/script cancel-request"),
        TurnEnd::Stopped(Stop::EndTurn)
    );
    let asks = fixture.asks(1);
    let withdrawn = fixture.withdrawn(1);
    assert_eq!(withdrawn[0], (asks[0].key.clone(), Withdrawn::ByAgent));
    assert_eq!(agent.agent_text(), "withdrawn: -32800");
    assert!(
        agent
            .adapter
            .handle()
            .answer(&asks[0].key, &PermissionOptionId::new("allow"))
            .is_err()
    );
    agent.close();
}

#[test]
fn parallel_and_crossed_questions_are_each_answered() {
    let fixture = Fixture::new("parallel");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script permission-parallel");
    let asks = fixture.asks(2);
    let calls: FxHashSet<_> = asks
        .iter()
        .map(|ask| ask.request.tool_call.id.0.to_string())
        .collect();
    assert_eq!(calls, ["a".to_owned(), "b".to_owned()].into_iter().collect());
    let handle = agent.adapter.handle().clone();
    handle
        .answer(&asks[1].key, &PermissionOptionId::new("reject"))
        .expect("asked");
    handle
        .answer(&asks[0].key, &PermissionOptionId::new("allow"))
        .expect("asked");
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::EndTurn));
    assert_eq!(agent.agent_text(), "request 1: allow\nrequest 2: reject\n");
    agent.prompt_only("/script permission-crossed");
    let asks = fixture.asks(4);
    assert_eq!(
        asks[2].request.tool_call.id, asks[3].request.tool_call.id,
        "both about one call"
    );
    handle
        .answer(&asks[2].key, &PermissionOptionId::new("allow"))
        .expect("asked");
    handle
        .answer(&asks[3].key, &PermissionOptionId::new("reject"))
        .expect("asked");
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::EndTurn));
    assert!(fixture.client.withdrawn.lock().is_empty());
    agent.close();
}

#[test]
fn a_tool_update_revises_only_the_latest_of_two_commands() {
    let fixture = Fixture::new("crossed-commands");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script permission-crossed-commands");
    let asks = fixture.asks(3);
    assert_eq!(asks.len(), 3);
    for (ask, command) in asks.iter().zip(["make lint", "make test", "make install"]) {
        assert_eq!(ask.call.raw_input.as_ref().expect("input")["command"], command);
    }
    assert_eq!(asks[0].entry, asks[1].entry);
    assert!(asks[2].key.replaces(&asks[1].key));
    let handle = agent.adapter.handle();
    let allow = PermissionOptionId::new("allow");
    assert!(handle.answer(&asks[1].key, &allow).is_err());
    handle.answer(&asks[0].key, &allow).expect("original command");
    handle
        .answer(&asks[2].key, &PermissionOptionId::new("reject"))
        .expect("revised command");
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::EndTurn));
    assert_eq!(agent.agent_text(), "request 1: allow\nrequest 2: reject\n");
    agent.close();
}

#[test]
fn what_ned_does_not_know_is_survived() {
    let fixture = Fixture::new("unknown");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt("/script unknown-update");
    assert_eq!(agent.agent_text(), "before after");
    agent.prompt("/script unknown-content-item");
    let entries = agent.entries();
    assert!(
        entries.iter().any(|entry| matches!(entry, Entry::Message(message)
            if message.blocks == [Block::Unsupported("video".into())])),
        "{entries:?}"
    );
    let call = entries.iter().find_map(|entry| match entry {
        Entry::ToolCall(call) => Some(call),
        _ => None,
    });
    let content = &call.expect("the call").content;
    assert_eq!(content[0], Item::Unsupported("hologram".into()));
    assert!(matches!(content[1], Item::Known(_)));
    agent.prompt_only("/script unknown-option-kind");
    let ask = fixture.asks(1).remove(0);
    assert_eq!(ask.request.options[1].kind, None);
    assert_eq!(ask.request.options[1].kind_name, "allow_sometimes");
    agent
        .adapter
        .handle()
        .answer(&ask.key, &PermissionOptionId::new("sometimes"))
        .expect("an option of unknown kind can still be chosen");
    agent.turn_end();
    assert_eq!(
        agent.prompt("/script unknown-stop-reason"),
        TurnEnd::Stopped(Stop::Other("paused_for_lunch".into()))
    );
    agent.close();
}

#[test]
fn a_line_that_is_no_text_and_a_large_frame_are_survived() {
    let fixture = Fixture::new("large");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt("/script invalid-utf8");
    assert_eq!(agent.agent_text(), "survived");
    agent.prompt("/script large-frame");
    assert_eq!(agent.agent_text().len(), "survived".len() + (8 << 20));
    agent.close();
}

#[test]
fn a_frame_over_the_limit_closes_the_connection_with_the_reason() {
    let fixture = Fixture::new("over-limit");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script frame-over-limit");
    let ended = agent.turn_end();
    assert!(matches!(ended, TurnEnd::Failed(_)), "{ended:?}");
    assert_eq!(
        agent.end(),
        EndReason::Lost(CloseReason::TooLarge { limit: 64 << 20 })
    );
    agent.close();
}

#[test]
fn the_last_chunk_comes_before_the_end_of_the_turn_when_it_is_large() {
    let fixture = Fixture::new("offload");
    let offload = Offload::on(CpuPool::new(PoolConfig::small()));
    let mut agent = fixture.start_program(env!("CARGO_BIN_EXE_ned-test-acp").into(), &[], offload);
    agent.ready();
    for _ in 0..5 {
        agent.prompt("/script last-chunk-offload");
        assert!(agent.agent_text().ends_with(&"x".repeat(200 << 10)));
        agent.seen.clear();
    }
    agent.close();
}

#[test]
fn a_flood_is_held_back_and_arrives_whole() {
    let fixture = Fixture::new("flood");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script flood");
    // Pause the reader long enough for the queues to fill.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::EndTurn));
    let expected: String = (0..10_000).map(|n| format!("{n},")).collect();
    assert_eq!(agent.agent_text(), expected);
    agent.close();
}

#[test]
fn an_agent_that_answers_and_exits_while_the_core_is_behind_loses_nothing() {
    // Fill the delta stream and intake but leave room in the pipes for the agent to finish writing.
    const CHUNKS: usize = 3500;
    let fixture = Fixture::new("flood-exit");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only(&format!("/script flood-and-exit {CHUNKS}"));
    // Keep the core stalled past the connection's exit timeout.
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(agent.turn_end(), TurnEnd::Stopped(Stop::EndTurn));
    let EndReason::Exited(exit) = agent.end() else {
        panic!("{:?}", agent.seen.last())
    };
    assert_eq!(exit.status, "exited with code 0");
    let text = agent.agent_text();
    assert_eq!(text.len(), CHUNKS * 1024 + "last words".len());
    assert!(text.ends_with("last words"));
    agent.close();
}

#[test]
fn an_exit_in_the_middle_of_a_turn_ends_the_turn_and_says_how() {
    let fixture = Fixture::new("exit-mid-prompt");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script exit-mid-prompt");
    let TurnEnd::Failed(why) = agent.turn_end() else {
        panic!("{:?}", agent.seen)
    };
    assert!(why.contains("exited with code 5"), "{why}");
    let EndReason::Exited(exit) = agent.end() else {
        panic!("{:?}", agent.seen)
    };
    assert_eq!(exit.stderr, ["fake: crashing in the middle of a turn"]);
    assert_eq!(agent.agent_text(), "partial", "what came before the exit stays");
    agent.close();
}

#[test]
fn a_stderr_burst_before_the_exit_ends_up_in_the_reason() {
    let fixture = Fixture::new("stderr-burst");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.prompt_only("/script stdout-closed-stderr-burst");
    let EndReason::Exited(exit) = agent.end() else {
        panic!("{:?}", agent.seen)
    };
    assert_eq!(exit.status, "exited with code 1");
    assert_eq!(exit.stderr.len(), 50, "the last lines");
    assert_eq!(
        exit.stderr.last().map(String::as_str),
        Some("fake: stderr line 199")
    );
    agent.close();
}

#[test]
fn file_requests_reach_the_client_and_unknown_methods_do_not() {
    let fixture = Fixture::new("files");
    let folder = fixture.path("with space");
    std::fs::create_dir(&folder).expect("a folder");
    let notes = folder.join("notes.txt");
    std::fs::write(&notes, "the notes\n").expect("a file");
    let missing = folder.join("missing.txt");
    let mut agent = fixture.start(&[]);
    agent.ready();
    let specs = json!([
        {"path": notes.display().to_string(), "line": 2, "limit": 1},
        {"path": missing.display().to_string()}
    ]);
    agent.prompt(&format!("/script fs-read {specs}"));
    let reads = fixture.client.reads.lock().clone();
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert_eq!(reads[0].path, notes);
    assert_eq!((reads[0].line, reads[0].limit), (Some(2), Some(1)));
    assert_eq!(reads[1].path, missing);
    let text = agent.agent_text();
    assert!(
        text.contains(&format!("read {}: the notes\n", notes.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("read {}: error", missing.display())),
        "{text}"
    );
    agent.seen.clear();
    let written = fixture.path("written.txt");
    agent.prompt(&format!("/script fs-write {}", written.display()));
    assert_eq!(
        std::fs::read_to_string(&written).expect("written"),
        "written by ned-test-acp\n"
    );
    agent.seen.clear();
    agent.prompt("/script unknown-method");
    assert_eq!(agent.agent_text(), "unknown method answered -32601");
    agent.close();
}

#[test]
fn closing_ends_the_process() {
    let fixture = Fixture::new("close");
    let mut agent = fixture.start(&[]);
    agent.ready();
    agent.send(Command::Close);
    assert_eq!(agent.end(), EndReason::Closed);
    let job = agent.adapter.job().clone();
    let exit = fixture.block_on(job.exited());
    assert!(
        exit.success(),
        "the agent exits on its own once its input ends: {exit:?}"
    );
}

#[test]
fn a_batch_shim_starts_the_agent() {
    let fixture = Fixture::new("shim");
    let program: OsString = if ned_platform::RUNNING_ON_WINDOWS {
        // Agents installed by npm start through a `.cmd` shim on Windows.
        let shim = fixture.path("ned-test-acp.cmd");
        let exe = env!("CARGO_BIN_EXE_ned-test-acp");
        std::fs::write(&shim, format!("@\"{exe}\" %*\r\n")).expect("the shim");
        shim.into()
    } else {
        env!("CARGO_BIN_EXE_ned-test-acp").into()
    };
    let mut agent = fixture.start_program(program, &["--scenario", "ok"], Offload::inline());
    agent.ready();
    assert_eq!(agent.prompt("through a shim"), TurnEnd::Stopped(Stop::EndTurn));
    assert_eq!(agent.agent_text(), "You said: through a shim");
    agent.close();
}

#[test]
fn a_worker_the_agent_leaves_running_ends_with_it() {
    check_worker("/script leave-worker");
    if ned_platform::test_tools::unix_only("Windows uses a Job Object") {
        check_worker("/script leave-worker separate");
    }
}

fn leave_worker(agent: &mut Agent<'_>, script: &str) -> u32 {
    agent.ready();
    agent.prompt(script);
    let text = agent.agent_text();
    text.strip_prefix("worker ")
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("{text}"))
}

fn check_worker(script: &str) {
    let fixture = Fixture::new("worker");
    let mut agent = fixture.start(&[]);
    let worker = leave_worker(&mut agent, script);
    let inspector = ned_platform::proc::inspector();
    assert!(inspector.start_token(worker).is_some(), "the worker runs");
    // Only the agent exits on EOF. The worker keeps sleeping.
    agent.close();
    // Windows ends the processes of a job asynchronously.
    let deadline = Instant::now() + Duration::from_secs(5);
    while ned_platform::RUNNING_ON_WINDOWS
        && inspector.start_token(worker).is_some()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        inspector.start_token(worker).is_none(),
        "the job is over once its worker is gone"
    );
}

#[test]
fn runtime_shutdown_kills_a_worker_outside_the_live_adapter_group() {
    if !ned_platform::test_tools::unix_only("Windows uses a Job Object") {
        return;
    }
    let fixture = Fixture::new("worker-live");
    // The adapter and the worker it starts both inherit the ignored signal.
    let args = [
        "-c",
        "trap '' TERM; exec \"$0\"",
        env!("CARGO_BIN_EXE_ned-test-acp"),
    ];
    let mut agent = fixture.start_program(ned_platform::test_tools::posix_sh(), &args, Offload::inline());
    let worker = leave_worker(&mut agent, "/script leave-worker separate");
    let leader = fixture.block_on(agent.adapter.job().started()).expect("running");
    assert!(ned_platform::proc::session_groups(leader).contains(&worker));
    fixture.jobs.kill_all();
    fixture.rt.shutdown_timeout(Duration::from_secs(1));
    let inspector = ned_platform::proc::inspector();
    eventually(|| inspector.start_token(leader).is_none() && inspector.start_token(worker).is_none());
}

/// The worker ignores TERM and outlives the adapter.
fn stubborn_worker(fixture: &Fixture) -> u32 {
    let script = "(trap '' TERM; exec sleep 30) </dev/null >/dev/null 2>&1 & echo $! >worker; exec \"$0\"";
    let shell = ned_platform::test_tools::posix_sh();
    let args = ["-c", script, env!("CARGO_BIN_EXE_ned-test-acp")];
    let mut agent = fixture.start_program(shell, &args, Offload::inline());
    agent.ready();
    let worker = std::fs::read_to_string(fixture.path("worker")).expect("the worker's pid");
    agent.send(Command::Close);
    agent.end();
    let log = Arc::clone(agent.adapter.handle().log());
    eventually(|| {
        log.after(0)
            .iter()
            .any(|entry| entry.text.contains("the process exited"))
    });
    worker.trim().parse().expect("a pid")
}

#[test]
fn a_ned_that_waits_for_its_jobs_leaves_no_worker_behind() {
    if !ned_platform::test_tools::unix_only("signals; a Job Object ends the workers on Windows") {
        return;
    }
    let fixture = Fixture::new("worker-quit");
    let worker = stubborn_worker(&fixture);
    fixture.jobs.kill_all();
    fixture.block_on(fixture.jobs.wait_empty());
    let inspector = ned_platform::proc::inspector();
    assert!(inspector.start_token(worker).is_none());
}

#[test]
fn a_runtime_that_stops_first_leaves_no_worker_behind() {
    if !ned_platform::test_tools::unix_only("signals; a Job Object ends the workers on Windows") {
        return;
    }
    let fixture = Fixture::new("worker-runtime");
    let worker = stubborn_worker(&fixture);
    let inspector = ned_platform::proc::inspector();
    assert!(inspector.start_token(worker).is_some(), "it ignores TERM");
    let Fixture { rt, scratch, .. } = fixture;
    rt.shutdown_timeout(Duration::from_secs(1));
    eventually(|| inspector.start_token(worker).is_none());
    drop(scratch);
}

#[test]
fn an_agent_that_closes_its_output_and_lives_on_ends_the_turn() {
    let fixture = Fixture::new("closed-output");
    // Keep stderr and the process alive even after the peer answers EOF by closing stdin.
    let script = "\"$0\"; exec >&-; exec \"$0\" --sleep-ms 60000";
    let shell = ned_platform::test_tools::posix_sh();
    let args = ["-c", script, env!("CARGO_BIN_EXE_ned-test-acp")];
    let mut agent = fixture.start_program(shell, &args, Offload::inline());
    agent.ready();
    agent.prompt_only("/script exit-mid-prompt");
    assert_eq!(agent.end(), EndReason::Lost(CloseReason::Eof));
    assert_eq!(agent.agent_text(), "partial");
    let turn = agent.turn_end();
    assert!(matches!(turn, TurnEnd::Failed(_)), "{turn:?}");
    agent.close();
}
