// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask bench` runs these ignored tests with the real `ned` client.
//! This thread plays both the UI and the clients while the core runs on its own thread.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_api::server::identity::{self, Grant};
use ned_api::server::policy::CallerClass;
use ned_api::server::{self, ServerOptions};
use ned_api_proto::client::Client;
use ned_api_proto::methods::{Empty, Initialize, InitializeParams, Ping};
use ned_app::assemble::{self, AssemblyConfig, CoreParts, UiParts};
use ned_app::headless::ext::api;
use ned_app::headless::fixtures::Fixture;
use ned_app::headless::isolation::Isolation;
use ned_app::headless::keys::{self, Typed};
use ned_app::runtime;
use ned_base::budget::{bench_percentile, bench_report};
use ned_base::{CpuPool, InputSeq, PoolConfig, RealClock, TermId, WireId};
use ned_core::command::Args;
use ned_core::files::visit::LoadTicket;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdFlags, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_display::{
    InputEvent, InputOrigin, KeyboardOpts, LifecycleEvent, MetricsTable, QuitSource, Snapshot, TextSource,
    UiMsg, chord_of,
};
use ned_platform::ipc::{Endpoint, instance};
use ned_rpc::RawJson;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

const NED: &str = env!("CARGO_BIN_EXE_ned");

const COLS: u32 = 120;
const ROWS: u32 = 40;

const WAIT_LIMIT: Duration = Duration::from_secs(30);

const AGENT_WAIT: Duration = Duration::from_secs(5);

struct Live {
    ui: UiParts,
    sender: CoreSender,
    woken: mpsc::Receiver<()>,
    shown: Arc<Snapshot>,
    next_seq: u64,
    core_thread: Option<thread::JoinHandle<()>>,
    services: Runtime,
    socket: Endpoint,
    fixture: Fixture,
    _isolation: Isolation,
}

impl Live {
    fn start(files: &[(&str, &str)]) -> Live {
        assemble::init_process();
        let isolation = Isolation::new().expect("private directories");
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        let fixture = Fixture::new(isolation.root(), &files).expect("the fixture is written");
        let services = runtime::services_runtime().expect("the services runtime starts");
        let (woke, woken) = mpsc::channel();
        let size_px = (COLS * 8, ROWS * 20);
        let dirs = isolation.dirs().clone();
        let config = AssemblyConfig {
            clock: Arc::new(RealClock),
            services_rt: services.handle().clone(),
            cpu: CpuPool::new(PoolConfig::for_machine()),
            dirs: dirs.clone(),
            cwd: fixture.dir().to_path_buf(),
            size_px,
            scale: 1.0,
            metrics: MetricsTable::fixed(8, 20, 15),
            wake_ui: Arc::new(move || {
                let _ = woke.send(());
            }),
            services: api::services(),
        };
        let (core_parts, ui) = assemble::parts(config);
        isolation.isolate_children(&core_parts.services.env);
        let sender = core_parts.services.core.clone();
        let core_thread = thread::Builder::new()
            .name("ned-core".to_owned())
            .spawn(move || run_core(core_parts))
            .expect("the core thread starts");
        let mut live = Live {
            ui,
            sender,
            woken,
            shown: Arc::new(Snapshot::default()),
            next_seq: 1,
            core_thread: Some(core_thread),
            services,
            socket: Endpoint::named(""),
            fixture,
            _isolation: isolation,
        };
        let frame = live
            .call(|cx| cx.editor().focused_frame())
            .expect("the editor has a frame");
        live.ui.input.send(UiMsg::Resize {
            frame,
            size_px,
            scale: 1.0,
        });
        live.wait(|s| !s.frames.is_empty());
        let options = ServerOptions {
            dir: instance::socket_dir(dirs.runtime(), dirs.app()),
            cli: Some(PathBuf::from(NED)),
            export: true,
            secondary: false,
        };
        let running = live
            .call(move |cx| server::start(cx, options).map_err(|e| e.to_string()))
            .expect("the server starts");
        live.socket = live
            .services
            .block_on(running.ready())
            .expect("the server listens")
            .socket;
        live
    }

    fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut Cx<'_>) -> R + Send + 'static) -> R {
        self.services
            .block_on(self.sender.call("bench", f))
            .expect("the core runs")
    }

    fn register(&self, name: &'static str, make_handler: fn() -> Handler) {
        self.call(move |cx| {
            let unit = cx.editor().units.open("bench");
            let mut def = CommandDef::anywhere(name, "A bench command.", make_handler());
            def.flags |= CmdFlags::AGENT_SAFE;
            Registrar::new(cx.editor(), unit, OwnerClass::Base)
                .command(def)
                .expect("registered");
        });
    }

    fn timed_calls(
        &self,
        client: &Client,
        method: &str,
        params: serde_json::Value,
        rounds: usize,
    ) -> Duration {
        let params = RawJson::encode(&params).expect("encoded");
        let mut times = self.services.block_on(async {
            let mut times = Vec::with_capacity(rounds);
            for round in 0..rounds + rounds / 10 {
                let started = Instant::now();
                client
                    .call(method, Some(params.clone()))
                    .await
                    .unwrap_or_else(|err| panic!("{method}: {err}"));
                if round >= rounds / 10 {
                    times.push(started.elapsed());
                }
            }
            times
        });
        median(&mut times)
    }

    fn user(&self) -> Client {
        self.services
            .block_on(Client::connect(&self.socket))
            .expect("connected")
    }

    fn agent(&self) -> Client {
        let token = self.call(|cx| {
            identity::roles(cx.editor())
                .expect("the roles")
                .issue_token(Grant {
                    class: CallerClass::Agent,
                    session: None,
                })
                .expect("a token")
        });
        self.services.block_on(async {
            let client = Client::connect(&self.socket).await.expect("connected");
            let params = InitializeParams {
                token: Some(token),
                ..InitializeParams::default()
            };
            client.request::<Initialize>(&params).await.expect("initialized");
            client
        })
    }

    /// Wait for loading to finish so it cannot affect the next round.
    fn read_and_drop(&self, name: &str) {
        let name = name.to_owned();
        let ticket = self.call(move |cx| {
            let ed = cx.editor();
            LoadTicket::of(ed, ed.buffers.by_name(&name).expect("the file was handed off"))
        });
        let buffer = self.services.block_on(async {
            tokio::time::timeout(WAIT_LIMIT, ticket.wait(true, &ned_base::CancelToken::never()))
                .await
                .expect("load timed out")
                .expect("file loaded")
        });
        self.call(move |cx| {
            cx.editor().kill_buffer(buffer);
        });
    }

    fn send(&mut self, typed: Typed) -> InputSeq {
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        let event = match typed {
            Typed::Key(key) => {
                let chord = chord_of(&key, &KeyboardOpts::default()).expect("the key has a chord");
                InputEvent::Key {
                    seq,
                    key,
                    chord,
                    interrupt: None,
                    bypassed: false,
                    origin: InputOrigin::Interactive,
                }
            }
            Typed::Text(text) => InputEvent::Text {
                seq,
                text: text.into_boxed_str(),
                source: TextSource::Ime,
            },
        };
        self.ui.input.send(UiMsg::Input(event));
        seq
    }

    fn wait(&mut self, done: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            if self.ui.snapshots.pending() {
                self.shown = self.ui.snapshots.take();
            }
            if done(&self.shown) {
                return Arc::clone(&self.shown);
            }
            self.woken
                .recv_timeout(
                    deadline
                        .checked_duration_since(Instant::now())
                        .expect("snapshot timed out"),
                )
                .expect("the core publishes a snapshot in time");
        }
    }

    fn timed_text(&mut self, text: &str) -> Vec<Duration> {
        keys::typing(text)
            .into_iter()
            .map(|typed| {
                let seq = self.send(typed);
                core_time(&self.wait(|s| s.input_seq >= seq))
            })
            .collect()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.ui
            .input
            .send(UiMsg::Lifecycle(LifecycleEvent::QuitRequested {
                source: QuitSource::Ended,
            }));
        if let Some(core) = self.core_thread.take()
            && let Err(panic) = core.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

fn run_core(parts: CoreParts) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the core runtime starts");
    let local = LocalSet::new();
    let core = local
        .block_on(&rt, async { assemble::build_core(parts) })
        .expect("the editor assembles");
    local.block_on(&rt, core.run());
}

/// The core's time for the newest input of `s`: from its dispatch to the publish of `s`.
fn core_time(s: &Snapshot) -> Duration {
    Duration::from_micros(s.times.published.saturating_sub(s.times.core_start))
}

fn median(times: &mut [Duration]) -> Duration {
    times.sort();
    times.get(times.len() / 2).copied().unwrap_or_default()
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e7).round() / 1e4
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B22"]
fn b22_api_request() {
    let live = Live::start(&[]);
    let mut times = live.services.block_on(async {
        let client = Client::connect(&live.socket).await.expect("connected");
        let mut times = Vec::with_capacity(2_000);
        for round in 0..2_200 {
            let started = Instant::now();
            client.request::<Ping>(&Empty {}).await.expect("pong");
            if round >= 200 {
                times.push(started.elapsed());
            }
        }
        times
    });
    bench_report("B22", "api_request", ms(median(&mut times)), "ms");
}

fn text_of(bytes: usize) -> String {
    (0..bytes / 64).map(|n| format!("{n:063}\n")).collect()
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B22"]
fn b22_api_methods() {
    let text = text_of(64 << 10);
    let live = Live::start(&[("read.txt", &text), ("edit.txt", "x\n")]);
    let user = live.user();
    for name in ["read.txt", "edit.txt"] {
        let path = live.fixture.dir().join(name).display().to_string();
        let opened = RawJson::encode(&serde_json::json!({ "path": path })).expect("encoded");
        live.services
            .block_on(user.call("file.open", Some(opened)))
            .expect("opened");
    }
    let read = live.fixture.dir().join("read.txt").display().to_string();
    let time = live.timed_calls(&user, "buffer.read", serde_json::json!({ "path": read }), 1_000);
    bench_report("B22", "api_read", ms(time), "ms");
    let edit = live.fixture.dir().join("edit.txt").display().to_string();
    let insert = serde_json::json!({
        "path": edit,
        "edits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                    "text": "y" }],
    });
    let time = live.timed_calls(&user, "buffer.edit", insert, 1_000);
    bench_report("B22", "api_edit", ms(time), "ms");
    live.register("bench.noop", || Handler::Sync(noop));
    let agent = live.agent();
    let run = serde_json::json!({ "name": "bench.noop" });
    let time = live.timed_calls(&agent, "command.run", run, 500);
    bench_report("B22", "api_agent_command", ms(time), "ms");
}

fn noop(_cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    Ok(())
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B22"]
fn b22_cli_round_trip() {
    let live = Live::start(&[]);
    let mut times = Vec::with_capacity(100);
    for round in 0..110 {
        let started = Instant::now();
        let out = Command::new(NED)
            .arg("ping")
            .env("NED_SOCKET", live.socket.as_os_str())
            .env_remove("NED_TOKEN")
            .output()
            .expect("ned runs");
        assert!(out.status.success(), "{out:?}");
        if round >= 10 {
            times.push(started.elapsed());
        }
    }
    bench_report("B22", "cli_round_trip", ms(median(&mut times)), "ms");
}

#[test]
#[ignore = "a bench: cargo xtask bench --report B22"]
fn b22_handoff() {
    let live = Live::start(&[]);
    // Register the shell as a terminal so the editor treats its commands as the user's.
    let mut shell = Command::new(ned_platform::test_tools::posix_sh())
        .args([
            "-c",
            "while read -r file; do \"$0\" \"$file\" || exit $?; echo done; done",
        ])
        .arg(NED)
        .envs(ned_platform::test_tools::posix_env())
        .env("NED_SOCKET", live.socket.as_os_str())
        .env_remove("NED_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the shell starts");
    let roles = live.call(|cx| identity::roles(cx.editor()).expect("the roles"));
    roles.register_terminal(shell.id(), TermId::from_wire((1 << 32) | 1).expect("an id"));
    let mut input = shell.stdin.take().expect("its input");
    let mut output = BufReader::new(shell.stdout.take().expect("its output"));
    let text = text_of(1 << 20);
    let mut times = Vec::with_capacity(50);
    let mut line = String::new();
    for round in 0..60 {
        // Use a fresh file so caching can't hide a wait for loading.
        let name = format!("hand-{round}.txt");
        let file = live.fixture.dir().join(&name);
        std::fs::write(&file, &text).expect("the file is written");
        let started = Instant::now();
        writeln!(input, "{}", file.display()).expect("a line typed");
        line.clear();
        if output.read_line(&mut line).expect("the shell answers") == 0 {
            panic!("hand-off failed: {}", shell.wait().expect("the shell ends"));
        }
        let elapsed = started.elapsed();
        assert_eq!(line, "done\n", "the hand-off ran");
        if round >= 10 {
            times.push(elapsed);
        }
        live.read_and_drop(&name);
        std::fs::remove_file(&file).expect("the file is removed");
    }
    drop(input);
    shell.wait().expect("the shell ends");
    bench_report("B22", "handoff", ms(median(&mut times)), "ms");
}

fn agent_wait(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let until = core.services().clock.now() + AGENT_WAIT;
        core.read(|r| {
            r.editor()
                .ext
                .get::<mpsc::Sender<Instant>>()
                .expect("the bench signal")
                .send(until)
                .expect("the bench is waiting")
        })?;
        core.sleep_until(until).await;
        Ok(())
    })
}

// A waiting background command must leave the input gate free for the next batch.
#[test]
#[ignore = "a bench: cargo xtask bench --report B2"]
fn b2_core_batch_while_an_agent_command_awaits() {
    let mut live = Live::start(&[]);
    let (started_wait, waiting) = mpsc::channel::<Instant>();
    live.call(move |cx| {
        cx.editor().ext.insert(started_wait);
    });
    live.register("bench.wait", || Handler::Async(agent_wait));
    let agent = live.agent();
    let run = live.services.spawn(async move {
        let params = RawJson::encode(&serde_json::json!({ "name": "bench.wait" })).expect("encoded");
        agent.call("command.run", Some(params)).await
    });
    let until = waiting
        .recv_timeout(WAIT_LIMIT)
        .expect("the command started waiting");
    let warm = live.timed_text("warming up the caches ");
    drop(warm);
    let line = "the user types while the agent's command waits for five seconds ";
    let mut times = Vec::new();
    for _ in 0..3 {
        times.extend(live.timed_text(line));
    }
    assert!(
        Instant::now() < until,
        "the keys were measured while the command awaited"
    );
    assert!(!run.is_finished(), "the agent's command still awaits");
    let ran = live.services.block_on(run).expect("the call task");
    assert!(ran.is_ok(), "the agent's command ran: {ran:?}");
    bench_report("B2", "core_batch_p50", ms(bench_percentile(&times, 50)), "ms");
    bench_report("B2", "core_batch_p99", ms(bench_percentile(&times, 99)), "ms");
}
