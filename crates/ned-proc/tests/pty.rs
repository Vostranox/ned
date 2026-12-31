// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::time::Duration;

use ned_platform::pty::InputFailure;
use ned_proc::{ExitInfo, ExitStatus, JobError, JobSpec, OutputBatch, OutputSink};
use support::{Record, jobs, pty_shell, runtime, wait_until};

#[test]
fn closing_terminal_input_delivers_a_partial_line_then_eof() {
    if !ned_platform::test_tools::unix_only("ConPTY uses a different end of input") {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let script = "stty icanon iexten -echo -echonl -opost eof '^A' lnext '^V' && printf ready && exec cat";
    for (input, output) in [("hello", "readyhello"), ("hello\x16\n", "readyhello\n")] {
        let record = Record::default();
        let handle = jobs.spawn(pty_shell(script), record.sink());
        let _stop = handle.terminate_on_drop();
        let limit = Duration::from_secs(5);
        assert!(record.wait_for("ready", limit));
        handle.write(input.into()).expect("a partial line");
        handle.close_stdin();
        let exit = rt
            .block_on(async { tokio::time::timeout(limit, handle.exited()).await })
            .expect("cat reached EOF");
        assert_eq!(exit.status, ExitStatus::Code(0));
        assert_eq!(record.output(), output);
    }
}

#[test]
fn secret_lines_echo_only_the_newline_and_leave_ordinary_echo_on() {
    if !ned_platform::test_tools::unix_only("ConPTY has no line and echo flags") {
        return;
    }
    check_secret_lines("hidden", 50);
    if let Some(limit) = ned_platform::pty::CANONICAL_LINE_LIMIT {
        // Each line fits with its delimiter, but the queued answers cannot all fit at once.
        check_secret_lines(&"X".repeat(limit), 3);
    }
}

fn check_secret_lines(answer: &str, count: usize) {
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let script = format!(
        "stty icanon echo -echonl -opost && printf ready && \
         i=0; while [ $i -lt {count} ]; do read a && [ \"$a\" = {answer} ] || exit 1; \
         i=$((i+1)); done; printf name; read name && [ \"$name\" = visible ]"
    );
    let handle = jobs.spawn(pty_shell(&script), record.sink());
    let _stop = handle.terminate_on_drop();
    let limit = Duration::from_secs(5);
    assert!(record.wait_for("ready", limit));
    let receipts: Vec<_> = (0..count)
        .map(|_| handle.write_secret(format!("{answer}\n").into()).expect("secret"))
        .collect();
    assert!(record.wait_for("name", limit));
    for receipt in receipts {
        rt.block_on(receipt).expect("secret delivered");
    }
    assert!(!handle.hidden_input());
    handle.write("visible\n".into()).expect("ordinary input");
    assert!(record.wait_for("visible", limit));
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
    assert_eq!(
        record.output(),
        format!("ready{}namevisible\n", "\n".repeat(count))
    );
}

#[test]
fn unrelated_output_cannot_unmask_queued_answers() {
    if !ned_platform::test_tools::unix_only("ConPTY has no line and echo flags") {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let script = "stty icanon echo -echonl -opost && printf ready && read start || exit 1; \
                  (i=0; while [ $i -lt 3000 ]; do echo P; i=$((i+1)); done) & noise=$!; \
                  i=0; while [ $i -lt 50 ]; do echo P; read a && [ \"$a\" = XXXXXXXX ] || exit 2; \
                  i=$((i+1)); done; read name && [ \"$name\" = visible ] || exit 3; wait $noise";
    let handle = jobs.spawn(pty_shell(script), record.sink());
    let _stop = handle.terminate_on_drop();
    let limit = Duration::from_secs(10);
    assert!(record.wait_for("ready", limit));
    handle.write("start\n".into()).expect("start");
    assert!(record.wait_for("P", limit));
    let receipts: Vec<_> = (0..50)
        .map(|_| handle.write_secret("XXXXXXXX\n".into()).expect("secret"))
        .collect();
    handle.write("visible\n".into()).expect("ordinary input");
    let exit = rt
        .block_on(async { tokio::time::timeout(limit, handle.exited()).await })
        .expect("all answers read");
    assert_eq!(exit.status, ExitStatus::Code(0));
    for receipt in receipts {
        rt.block_on(receipt).expect("secret delivered");
    }
    let output = record.output();
    assert!(!output.contains('X'));
    assert_eq!(output.matches("visible").count(), 1);
    assert_eq!(output.matches('P').count(), 3050);

    check_before_read(&rt, &jobs, "XXXXXXXX\n", "\x12visible\n");
    check_before_read(&rt, &jobs, "XXXXXXXX\x16\n", "\x12visible\n");
    check_before_read(&rt, &jobs, "XXXXXXXX\n", "first\nvisible\n");
    // Each control echoes as two bytes. Fill Darwin's 1,024-byte output
    // queue in one write while the input still fits without a reader.
    let full = format!("{}visible\n", "\x01".repeat(512));
    check_before_read(&rt, &jobs, "XXXXXXXX\n", &full);
}

fn check_before_read(rt: &tokio::runtime::Runtime, jobs: &ned_proc::Jobs, secret: &'static str, input: &str) {
    // Even a blocked consumer of the echo must not strand the newline.
    struct HoldEcho(Record, std::sync::mpsc::Receiver<()>);
    impl OutputSink for HoldEcho {
        fn batch(&mut self, batch: OutputBatch) {
            self.0.batch(batch);
            if self.0.output().contains("visible") {
                let _ = self.1.recv();
            }
        }

        fn exited(&mut self, info: &ExitInfo) {
            self.0.exited(info);
        }
    }

    // Leave all the input unread until the visible text arrives.
    let script = r"
import signal, sys, termios
flags = termios.tcgetattr(0)
flags[1] &= ~termios.OPOST
flags[3] |= termios.ICANON | termios.IEXTEN | termios.ECHO | termios.ECHOCTL
flags[6][termios.VLNEXT] = b'\x16'
flags[6][termios.VREPRINT] = b'\x12'
termios.tcsetattr(0, termios.TCSANOW, flags)
gate = {signal.SIGWINCH}
signal.pthread_sigmask(signal.SIG_BLOCK, gate)
# A resize would otherwise be ignored on systems that discard blocked, ignored signals.
signal.signal(signal.SIGWINCH, lambda *_: None)
print('ready', flush=True)
signal.sigwait(gate)
assert sys.stdin.readline() == 'XXXXXXXX\n'
for line in sys.argv[1].splitlines(keepends=True):
    assert sys.stdin.readline() == line
";
    let expected = input.strip_prefix('\x12').unwrap_or(input);
    let spec = JobSpec {
        program: "python3".into(),
        args: vec!["-I".into(), "-c".into(), script.into(), expected.into()],
        ..pty_shell("")
    };
    let record = Record::default();
    let (resume, wait) = std::sync::mpsc::channel();
    let handle = jobs.spawn(spec, Box::new(HoldEcho(record.clone(), wait)));
    let _stop = handle.terminate_on_drop();
    let limit = Duration::from_secs(5);
    assert!(record.wait_for("ready", limit));
    let hidden = handle.write_secret(secret.into()).expect("secret");
    let ordinary = handle
        .write_confirmed(input.to_owned().into())
        .expect("ordinary input");
    assert!(record.wait_for("visible", limit));
    rt.block_on(async {
        tokio::time::timeout(limit, async {
            hidden.await.expect("secret delivered");
            ordinary.await.expect("ordinary input delivered");
        })
        .await
        .expect("both lines delivered while the echo handler waits");
    });
    drop(resume);
    handle.resize(ned_proc::PtySize::of_cells(90, 30, 8, 16));
    let exit = rt
        .block_on(async { tokio::time::timeout(limit, handle.exited()).await })
        .expect("all lines read");
    let output = record.output();
    assert_eq!(exit.status, ExitStatus::Code(0), "{output}");
    assert!(!output.contains('X'));
    assert_eq!(output.matches("visible").count(), 1);
    if input == expected {
        assert_eq!(output, format!("ready\n\n{}", input.replace('\x01', "^A")));
    }
}

#[test]
fn an_ordinary_answer_after_a_secret_respects_the_readers_echo_setting() {
    if !ned_platform::test_tools::unix_only("ConPTY has no line and echo flags") {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let script = "stty icanon echo -echonl -opost && printf ready && read a && [ \"$a\" = XXXXXXXX ] && \
                  stty -echo && printf next && read b && [ \"$b\" = quiet ]";
    let handle = jobs.spawn(pty_shell(script), record.sink());
    let _stop = handle.terminate_on_drop();
    let limit = Duration::from_secs(5);
    assert!(record.wait_for("ready", limit));
    let hidden = handle.write_secret("XXXXXXXX\n".into()).expect("secret");
    assert!(record.wait_for("next", limit));
    assert!(handle.hidden_input());
    let ordinary = handle.write_confirmed("quiet\n".into()).expect("ordinary input");
    let exit = rt
        .block_on(async { tokio::time::timeout(limit, handle.exited()).await })
        .expect("both answers read");
    assert_eq!(exit.status, ExitStatus::Code(0));
    rt.block_on(hidden).expect("secret delivered");
    rt.block_on(ordinary).expect("ordinary input delivered");
    assert_eq!(record.output(), "ready\nnext");
}

#[test]
fn an_oversized_submission_queued_before_startup_is_checked_before_its_first_byte() {
    let Some(limit) = ned_platform::pty::CANONICAL_LINE_LIMIT else {
        return;
    };
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let (start, wait) = std::sync::mpsc::channel();
    let handle = jobs.spawn_prepared(
        pty_shell("read a && [ \"$a\" = next ]"),
        record.sink(),
        Some(Box::new(move |_| {
            let _ = wait.recv();
        })),
    );
    let _stop = handle.terminate_on_drop();
    assert_eq!(handle.line_limit(), None);
    let rejected = handle
        .write_if_raw(format!("first\n{}\n", "X".repeat(limit + 1)).into(), false)
        .expect("queued");
    handle.write("next\n".into()).expect("next answer");
    start.send(()).expect("start the job");
    assert_eq!(rt.block_on(rejected), Err(InputFailure::LineTooLong(limit)));
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
    assert!(!record.output().contains("first"));
}

#[test]
fn a_noncanonical_reader_can_receive_an_oversized_line() {
    let Some(limit) = ned_platform::pty::CANONICAL_LINE_LIMIT else {
        return;
    };
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let script = "stty -icanon -echo min 1 time 0 && printf ready && read a && printf 'size=%d' \"${#a}\"";
    let handle = jobs.spawn(pty_shell(script), record.sink());
    let _stop = handle.terminate_on_drop();
    assert!(record.wait_for("ready", Duration::from_secs(5)));
    let line = "X".repeat(limit + 1);
    let receipt = handle
        .write_if_raw(format!("{line}\n").into(), false)
        .expect("queued");
    rt.block_on(receipt).expect("whole raw line delivered");
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
    assert_eq!(record.output(), format!("readysize={}", line.len()));
}

#[test]
fn a_hidden_line_can_begin_without_terminal_output() {
    if !ned_platform::test_tools::unix_only("ConPTY has no line and echo flags") {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let script = "stty -icanon -echo -echonl min 1 time 0 && printf ready && read first && \
                  stty icanon && read secret && \
                  stty echo && printf visible && read last";
    let handle = jobs.spawn(pty_shell(script), record.sink());
    let _stop = handle.terminate_on_drop();
    let limit = Duration::from_secs(5);
    assert!(record.wait_for("ready", limit));
    assert!(!handle.hidden_input(), "shell line editing also turns echo off");
    assert_eq!(handle.line_limit(), None);
    handle.write("\n".into()).expect("first key");
    assert!(wait_until(limit, || handle.hidden_input()), "hidden line");
    handle.write("\n".into()).expect("hidden line");
    assert!(record.wait_for("visible", limit));
    assert!(!handle.hidden_input(), "visible line");
    handle.write("\n".into()).expect("last line");
    assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
}

/// Call `tcgetpgrp` directly. On macOS `sh` can acquire a controlling terminal at startup
/// and mask a missing one.
#[test]
fn the_terminal_is_the_jobs_controlling_terminal() {
    if !ned_platform::test_tools::unix_only("a pseudoconsole is no controlling terminal") {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let record = Record::default();
    let spec = JobSpec {
        program: "python3".into(),
        args: vec![
            "-I".into(),
            "-c".into(),
            "import os; print(os.tcgetpgrp(0), os.getsid(0))".into(),
        ],
        ..pty_shell("")
    };
    let handle = jobs.spawn(spec, record.sink());
    let pid = rt.block_on(handle.started()).expect("starts");
    let status = rt.block_on(handle.exited()).status;
    let output = record.output();
    assert_eq!(status, ExitStatus::Code(0), "{output}");
    assert_eq!(
        output.trim(),
        format!("{pid} {pid}"),
        "its foreground group and session"
    );
}

#[test]
fn a_terminal_no_process_holds_any_more_takes_no_input() {
    if !ned_platform::test_tools::unix_only(
        "a pseudoconsole's input is conhost's, which reads it as long as the console lives, whoever \
         else holds it",
    ) {
        return;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let handle = jobs.spawn(
        pty_shell("exec sleep 30 </dev/null >/dev/null 2>&1"),
        Record::default().sink(),
    );
    rt.block_on(handle.started()).expect("starts");
    if ned_platform::pty::SESSION_HOLDS_TERMINAL {
        // On macOS the session holds the controlling terminal open until it ends.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(handle.write("x".into()), Ok(()), "the session holds the terminal");
        assert_eq!(jobs.list().len(), 1, "the job still runs");
        handle.terminate();
        rt.block_on(handle.exited());
        assert!(
            wait_until(Duration::from_secs(5), || handle.write("x".into())
                == Err(JobError::Exited)),
            "input after the end is refused"
        );
        return;
    }
    assert!(
        wait_until(Duration::from_secs(5), || handle.write("x".into())
            == Err(JobError::Exited)),
        "input to a terminal nobody holds is refused"
    );
    assert_eq!(jobs.list().len(), 1, "the job still runs");
    handle.terminate();
    rt.block_on(handle.exited());
}
