// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::BufferId;
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source};
use ned_core::runtime::TaskScope;
use ned_core::session::{record, restore};
use ned_core::value::Value;
use ned_display::{ImePurpose, TermState};
use ned_platform::fs::vfs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
use ned_platform::proc::Group;
use ned_term::manager::{self, Placement, TermKind, TermSpec};
use parking_lot::Mutex;

use common::harness;

const LIMIT: Duration = Duration::from_secs(10);

fn group_alive(leader: u32) -> bool {
    Group::led_by(leader).is_ok_and(|group| group.exists())
}

fn open(h: &mut Harness, name: &str, argv: &[&str]) -> BufferId {
    let spec = TermSpec {
        name: Arc::from(name),
        kind: TermKind::Command,
        argv: ned_platform::test_tools::posix_argv(argv),
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Popup,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    h.settle();
    b
}

fn pid(h: &mut Harness, b: BufferId) -> u32 {
    let job = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .and_then(|t| t.job_handle().cloned())
        .expect("a job");
    h.services_runtime()
        .block_on(async { tokio::time::timeout(LIMIT, job.started()).await })
        .expect("in time")
        .expect("started")
}

#[test]
fn a_screen_switch_between_output_events_keeps_the_live_clock() {
    let mut h = harness();
    if !common::engine(&mut h) {
        return;
    }
    let mut spec = common::spec(&h, "build", "echo ready; read answer");
    spec.placement = Placement::Hidden;
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("build");
    assert!(common::wait_screen(&mut h, b, "ready"));
    h.keys("M-x").type_text("live.side_focus").keys("RET").settle();
    assert!(h.screen().contains("running"), "{}", h.screen());
    let term = h
        .update(|cx| manager::terminal(cx.editor(), b))
        .expect("terminal");
    let primary = term.modes().load();
    assert!(!primary.alt_screen);
    // The panel ticks between two PTY publications with no intervening output event.
    term.modes().publish(ned_vt::VtInputModes {
        alt_screen: true,
        ..primary
    });
    h.advance(Duration::from_secs(1)).settle();
    term.modes().publish(primary);
    assert!(h.screen().contains("running"), "{}", h.screen());
    h.advance(Duration::from_secs(1)).settle();
    assert!(h.screen().contains("running"), "{}", h.screen());
    h.update(|cx| manager::end(cx.editor(), b));
}

#[test]
fn a_terminal_that_gets_no_access_token_does_not_start() {
    let mut h = harness();
    let roles = h
        .update(|cx| ned_api::server::identity::roles(cx.editor()))
        .expect("the API's roles");
    roles.take_randomness_from(|_| Err(getrandom::Error::UNSUPPORTED));
    let spec = TermSpec {
        name: Arc::from("tokenless"),
        kind: TermKind::Command,
        argv: ned_platform::test_tools::posix_argv(&["/bin/sh", "-c", "echo ran > ran"]),
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Popup,
        state: TermState::Char,
        follow: false,
    };
    let err = h
        .update(|cx| manager::spawn(cx, spec))
        .expect_err("no token, no terminal");
    assert!(
        err.to_string()
            .starts_with("Cannot create a terminal: cannot issue an access token"),
        "{err}"
    );
    h.settle();
    std::thread::sleep(Duration::from_millis(200));
    assert!(!h.path("ran").exists(), "its program never ran");
}

#[test]
fn a_killed_terminal_takes_its_whole_process_group_along() {
    let mut h = harness();
    let b = open(
        &mut h,
        "stubborn",
        &[
            "/bin/sh",
            "-c",
            "trap '' HUP TERM; sleep 1000 & echo ready > child-ready; wait",
        ],
    );
    let leader = pid(&mut h, b);
    h.wait_for(|h| h.path("child-ready").exists(), LIMIT)
        .expect("the traps and child are ready");
    assert!(group_alive(leader));
    h.update(|cx| cx.editor().kill_buffer(b));
    let deadline = Instant::now() + LIMIT;
    while group_alive(leader) && Instant::now() < deadline {
        h.settle();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !group_alive(leader),
        "group {leader} survived escalation, members {:?}, zombies {:?}",
        Group::led_by(leader).expect("group").members(),
        ned_platform::proc::zombie_children()
    );
    assert!(
        h.update(|cx| manager::terminals(cx.editor()).is_empty()),
        "the manager forgot it"
    );
}

/// The next settle processes any pending exit.
fn open_shown(h: &mut Harness, name: &str, kind: TermKind, argv: &[&str]) -> BufferId {
    let spec = TermSpec {
        name: Arc::from(name),
        kind,
        argv: ned_platform::test_tools::posix_argv(argv),
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Window,
        state: TermState::Char,
        follow: false,
    };
    h.update(|cx| manager::spawn(cx, spec)).expect("a terminal")
}

fn selected(h: &mut Harness) -> BufferId {
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.focused_view(ed.focused_frame()?)?;
        ed.views.get(view).map(|v| v.buffer)
    })
    .expect("a selected window")
}

fn on_go(then: &str) -> String {
    format!("while [ ! -e go ]; do sleep 0.02; done; {then}")
}

fn set_global(h: &mut Harness, name: &str, value: Value) {
    h.update(|cx| {
        let option = cx.editor().reg.options.id(name).expect("the option");
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(value),
            source: Source::Session,
        };
        store::set_now(cx, request).expect("a valid value");
    });
}

#[test]
fn a_quoted_shell_with_a_space_in_its_path_starts_whole() {
    let mut h = harness();
    let dir = h.fixture().dir().join("my shells");
    std::fs::create_dir_all(&dir).expect("a directory");
    let (sh, args): (_, &[&str]) = if ned_platform::RUNNING_ON_WINDOWS {
        // The space forces the launcher to quote the executable path for CreateProcess.
        let root = std::env::var_os("SystemRoot").expect("SystemRoot");
        let copy = dir.join("cmd.exe");
        std::fs::copy(std::path::Path::new(&root).join(r"System32\cmd.exe"), &copy)
            .expect("a copy of cmd.exe");
        const SCRIPT: &str = "echo ready > shell-ready & ping -n 30 127.0.0.1 >NUL & exit 3";
        (copy, &["/D", "/C", SCRIPT])
    } else {
        // Use a symlink because macOS kills a copy of /bin/sh outside its signed path.
        let link = dir.join("sh");
        ned_platform::test_tools::symlink("/bin/sh", &link).expect("a link to the shell");
        (link, &["-c", "echo ready > shell-ready; sleep 30; exit 3"])
    };
    let (last, rest) = args.split_last().expect("arguments");
    let quote = if ned_platform::RUNNING_ON_WINDOWS {
        '"'
    } else {
        '\''
    };
    let setting = format!("\"{}\" {} {quote}{}{quote}", sh.display(), rest.join(" "), last);
    set_global(&mut h, "terminal.shell", Value::Str(Arc::from(setting)));
    let b = open_shown(&mut h, "spaced", TermKind::Shell, &[]);
    let leader = pid(&mut h, b);
    // The PID can be available before the shell's arguments are visible in /proc.
    h.wait_for(|h| h.path("shell-ready").exists(), LIMIT)
        .expect("the shell started its command");
    let argv = ned_platform::proc::inspector().argv(leader);
    let expected: Vec<OsString> = std::iter::once(sh.into_os_string())
        .chain(args.iter().map(OsString::from))
        .collect();
    assert_eq!(argv, Some(expected));
    h.update(|cx| cx.editor().kill_buffer(b));
}

#[test]
fn a_terminal_takes_composed_text_in_char_and_passthrough_state_and_not_in_copy_state() {
    let mut h = harness();
    let b = open_shown(&mut h, "composing", TermKind::Command, &["sleep", "30"]);
    pid(&mut h, b);
    assert_eq!(selected(&mut h), b, "the terminal has the focus");
    let ime = |h: &mut Harness, state: TermState| {
        h.update(|cx| manager::set_state(cx, b, state))
            .expect("the state is set");
        h.settle();
        let request = h.snapshot().frames[0].ime;
        (request.allowed, request.purpose)
    };
    assert_eq!(
        ime(&mut h, TermState::Char),
        (true, ImePurpose::Terminal),
        "char state"
    );
    assert!(!ime(&mut h, TermState::Copy).0, "copy state");
    assert_eq!(
        ime(&mut h, TermState::Passthrough),
        (true, ImePurpose::Terminal),
        "passthrough state"
    );
    assert_eq!(
        ime(&mut h, TermState::Char),
        (true, ImePurpose::Terminal),
        "char state again"
    );
    h.update(|cx| cx.editor().kill_buffer(b));
}

struct SlowDir {
    disk: Arc<dyn Vfs>,
    gate: Arc<DirGate>,
}

#[derive(Default)]
struct DirGate {
    held: Mutex<Option<PathBuf>>,
    released: tokio::sync::Notify,
}

impl DirGate {
    fn release(&self) {
        *self.held.lock() = None;
        self.released.notify_waiters();
    }
}

impl Vfs for SlowDir {
    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let path = p.to_path_buf();
        Box::pin(async move {
            loop {
                let released = self.gate.released.notified();
                if self.gate.held.lock().as_ref() != Some(&path) {
                    return self.disk.stat(&path).await;
                }
                released.await;
            }
        })
    }

    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.disk.read(p)
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.disk.list_dir(p)
    }

    fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.disk.save(p, data, request)
    }
}

/// A lookup that finishes in the same turn as the kill could launch an invisible shell.
#[test]
fn a_terminal_killed_while_its_folder_is_looked_up_starts_no_shell() {
    let gate = Arc::new(DirGate::default());
    let slow = Arc::clone(&gate);
    let mut services = ned_app::headless::ext::services("term");
    services.vfs = Some(Arc::new(move |disk| {
        Arc::new(SlowDir {
            disk,
            gate: Arc::clone(&slow),
        })
    }));
    let mut h = Harness::new(HarnessOpts {
        services,
        ..HarnessOpts::default()
    })
    .expect("a harness");
    let b = open(&mut h, "saved", &["/bin/sh", "-c", &on_go("exit 0")]);
    let doc = h.update(|cx| record::capture(cx.editor()).doc);
    h.update(|cx| cx.editor().kill_buffer(b));
    h.settle();
    *gate.held.lock() = Some(h.fixture().dir().to_path_buf());
    h.update(|cx| {
        cx.spawn(TaskScope::Detached, "restore", move |core| {
            Box::pin(async move {
                let _ = restore::restore(&core, &doc).await;
            })
        });
    });
    h.settle();
    h.update(|cx| {
        let ed = cx.editor();
        let (holder, _) = ed
            .buffers
            .iter()
            .find(|(_, buffer)| restore::is_placeholder(buffer))
            .expect("the terminal waits for its folder");
        gate.release();
        ed.kill_buffer(holder);
    });
    h.settle();
    let left = h.update(|cx| manager::terminals(cx.editor()).len());
    assert_eq!(left, 0, "a hidden shell runs");
}
