// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! A local `/bin/sh` stands in for a costly first hop such as `wsl.exe` and logs each start.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ned_base::CancelToken;
use ned_platform::fs::ssh::{Hop, Method, Program, Reach, SshConfig, SshVfs, register_method};
use ned_proc::output::batch::BatchingSink;
use ned_proc::{
    Capture, ExitInfo, ExitStatus, JobError, JobIo, JobSpec, Jobs, KillPolicy, OutputBatch, OutputSink,
    OutputStream,
};
use support::{Record, shell};

static LOG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

static PROGRAM: Program = Program {
    argv: |hop: &Hop, line: &str| {
        let log = LOG.get().map(|log| log.display().to_string()).unwrap_or_default();
        [
            "/bin/sh",
            "-c",
            "echo \"run $1\" >> \"$3\"; exec /bin/sh -c \"$2\"",
            "relayprog",
            hop.host(),
            line,
            &log,
        ]
        .map(OsString::from)
        .to_vec()
    },
    env: &[],
    hosts: || Box::pin(std::future::ready(Ok(vec!["box".to_owned()]))),
};

/// Answer probes, then run the job but lose the connection before the first reply.
static LOSING: Program = Program {
    argv: |hop: &Hop, line: &str| {
        let log = LOG.get().map(|log| log.display().to_string()).unwrap_or_default();
        let line = if line == ned_platform::remote::relay::LOOP {
            format!(
                "t='{log}.losing'; mkdir -p \"$t\"; printf 'ned-relay-ready\\n'; \
                 while read -r n m k; do head -c \"$n\" > \"$t/l\"; \
                 if [ \"$m\" -gt 0 ]; then printf 'go\\n'; head -c \"$m\" > \"$t/i\"; i=$t/i; else i=/dev/null; fi; \
                 if [ -z \"$k\" ]; then sh \"$t/l\" < \"$i\" > \"$t/o\" 2> \"$t/e\"; s=$?; \
                 printf '%s %s %s\\n' \"$s\" $(wc -c < \"$t/o\") $(wc -c < \"$t/e\"); cat \"$t/o\" \"$t/e\"; \
                 else sh \"$t/l\" < \"$i\" > /dev/null 2>&1; exit 1; fi; done"
            )
        } else {
            line.to_owned()
        };
        [
            "/bin/sh",
            "-c",
            "exec /bin/sh -c \"$2\"",
            "losingprog",
            hop.host(),
            &line,
        ]
        .map(OsString::from)
        .to_vec()
    },
    env: &[],
    hosts: || Box::pin(std::future::ready(Ok(vec!["box".to_owned()]))),
};

struct Host {
    dir: PathBuf,
}

impl Host {
    fn new(rt: &tokio::runtime::Runtime) -> Host {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("relay-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).expect("a folder");
        LOG.get_or_init(|| dir.join("log"));
        register_method(Method {
            name: "relayprog",
            reach: Reach::Program(&PROGRAM),
            default_user: None,
        });
        let env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(name, _)| name != "HOME" && name != "TMPDIR")
            .chain(["HOME", "TMPDIR"].map(|name| (OsString::from(name), dir.join("home").into_os_string())))
            .collect();
        let vfs = SshVfs::new(SshConfig {
            rt: rt.handle().clone(),
            env: Arc::new(move || env.clone()),
            control_dir: dir.join("sockets"),
            events: Arc::new(|_| {}),
        });
        ned_platform::remote::provide(Arc::new(vfs));
        Host { dir }
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(self.dir.join("log"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn job(&self, script: &str) -> JobSpec {
        JobSpec {
            cwd: PathBuf::from(format!("/relayprog:box:{}", self.dir.display())),
            io: JobIo::Pipes {
                stdin: false,
                stdout: Capture::Stream,
                stderr: Capture::Stream,
            },
            extra_env: Vec::new(),
            ..shell(script)
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const HANG: Duration = Duration::from_secs(120);

fn ran(rt: &tokio::runtime::Runtime, jobs: &Jobs, spec: JobSpec) -> (String, ExitStatus) {
    let collector = ned_proc::Collector::limited(4096);
    let handle = jobs.spawn(spec, collector.sink());
    let exit = rt
        .block_on(async { tokio::time::timeout(HANG, handle.exited()).await })
        .expect("the job ends");
    assert!(
        collector.stdout_ended(),
        "all stdout arrived before the job ended"
    );
    let out = collector.finish(exit);
    (
        String::from_utf8(out.stdout.to_vec()).expect("UTF-8 from the test shell"),
        out.exit.status,
    )
}

fn check_debug(rt: &tokio::runtime::Runtime, host: &Host) {
    let mut spec = host.job("cat");
    if let JobIo::Pipes { stdin, .. } = &mut spec.io {
        *stdin = true;
    }
    spec.input = Some("private-input".into());
    spec.extra_env
        .push(("TOKEN".into(), Some("private-value".into())));
    let remote = rt
        .block_on(ned_proc::remote::localize(&mut spec))
        .expect("localized");
    let exposed = [format!("{remote:?}"), format!("{spec:?}")]
        .map(|shown| (shown.contains("private-input"), shown.contains("private-value")));
    assert_eq!(exposed, [(false, false); 2]);
}

/// Give the build a session of its own so killing the transport cannot stop it.
fn check_compile_stop(rt: &tokio::runtime::Runtime, jobs: &Jobs, host: &Host) {
    use ned_platform::env::shell::ShellKind;

    register_method(Method {
        name: "separate",
        reach: Reach::Wrap(|_, line| format!("setsid /bin/sh -c {}; exit $?", ShellKind::Posix.quote(line))),
        default_user: None,
    });
    let build = |script| {
        let mut spec = host.job(script);
        spec.cwd = PathBuf::from(format!("/relayprog:box|separate:box:{}", host.dir.display()));
        spec.context = ned_proc::ChildContext::Compile;
        spec.kill = KillPolicy::compile();
        spec
    };
    let limit = Duration::from_secs(10);
    let announced = |record: &Record| {
        assert!(record.wait_for("ready", limit), "{}", record.output());
        let output = record.output();
        let (pid, _) = output.split_once(" ready").expect("the build announced its pid");
        pid.parse::<ned_platform::proc::Pid>().expect("the build's pid")
    };
    let stubborn = "trap '' HUP INT TERM; echo $$ ready; exec sleep 30";
    let mut responsive = build("trap '' HUP TERM; echo $$ ready; exec sleep 30");
    // The responsive build must finish well before the second step.
    responsive.kill.steps[0].1 = Duration::from_secs(30);
    for spec in [build(stubborn), responsive] {
        let (conn, _) = ned_platform::remote::connection_of(&spec.cwd).expect("the build's connection");
        let record = Record::default();
        let handle = jobs.spawn(spec, record.sink());
        let _stop = handle.terminate_on_drop();
        let pid = announced(&record);
        ned_platform::remote::host::forget(&conn);
        let hosts = ned_platform::remote::hosts().expect("the host cache");
        rt.block_on(hosts.forget(conn.key())).expect("remote cleanup");
        let before = host.starts();
        handle.terminate();
        rt.block_on(async { tokio::time::timeout(limit, handle.exited()).await })
            .expect("the build ends");
        assert_eq!(host.starts(), before + 1, "one policy run on the host");
        assert!(support::members_of(pid).is_empty(), "still running at exit");
    }

    // Leave the last output in the reader until the transport has been reaped.
    struct HoldOutput(Record, std::sync::mpsc::Receiver<()>);
    impl OutputSink for HoldOutput {
        fn batch(&mut self, batch: OutputBatch) {
            self.0.batch(batch);
            if self.0.output().contains("ready") {
                let _ = self.1.recv();
            }
        }

        fn exited(&mut self, _: &ExitInfo) {}
    }
    let hold = |spec| {
        let (resume, release) = std::sync::mpsc::channel();
        let record = Record::default();
        let handle = jobs.spawn(spec, Box::new(HoldOutput(record.clone(), release)));
        let local = ned_platform::proc::Group::led_by(rt.block_on(handle.started()).expect("the transport"))
            .expect("a local group");
        (handle, resume, local, announced(&record))
    };
    let mut spec = build(stubborn);
    for (_, wait) in &mut spec.kill.steps {
        *wait = Duration::from_millis(100);
    }
    let (handle, resume, local, pid) = hold(spec);
    let _stop = handle.terminate_on_drop();
    local.signal(ned_proc::GroupSignal::Kill).expect("lost transport");
    assert!(support::wait_until(limit, || !local.exists()));
    let paused = ned_platform::proc::Spawner::global()
        .expect("the spawner")
        .pause();
    handle.terminate();
    assert!(support::wait_until(limit, || paused.holds("box")));
    drop(resume);
    // Let the policy request time out in the spawn queue. Cleanup must still hold the exit.
    let early =
        rt.block_on(async { tokio::time::timeout(Duration::from_millis(500), handle.exited()).await });
    assert!(early.is_err(), "exit before cleanup");
    drop(paused);
    rt.block_on(async { tokio::time::timeout(limit, handle.exited()).await })
        .expect("the last step reached the host");
    assert!(
        support::members_of(pid).is_empty(),
        "the build survived the transport"
    );

    // A closed session cannot confirm a stop even when the transport succeeded.
    let spec = build("echo $$ ready");
    let (conn, _) = ned_platform::remote::connection_of(&spec.cwd).expect("the build's connection");
    let (handle, resume, local, _) = hold(spec);
    assert!(support::wait_until(limit, || !local.exists()));
    rt.block_on(conn.close()).expect("closed");
    handle.terminate();
    drop(resume);
    let exit = rt
        .block_on(async { tokio::time::timeout(limit, handle.exited()).await })
        .expect("the unconfirmed stop ends");
    assert_eq!(exit.status, ExitStatus::Code(255));
}

struct SlowSink {
    batches: BatchingSink,
    callbacks: std::sync::mpsc::Sender<std::thread::ThreadId>,
}

impl OutputSink for SlowSink {
    fn batch(&mut self, batch: OutputBatch) {
        if batch.stream == OutputStream::Stderr {
            let _ = self.callbacks.send(std::thread::current().id());
        }
        self.batches.batch(batch);
    }

    fn exited(&mut self, exit: &ExitInfo) {
        let _ = self.callbacks.send(std::thread::current().id());
        self.batches.exited(exit);
    }
}

fn check_lost_connection(host: &Host, control: &tokio::runtime::Runtime, local: &Jobs) {
    use ned_base::{BatchLimits, batch_channel};
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("one services worker");
    let jobs = support::jobs(&rt);
    let worker = rt
        .block_on(rt.spawn(async { std::thread::current().id() }))
        .expect("worker");
    let limit = Duration::from_secs(10);
    let (callbacks, received) = std::sync::mpsc::channel();
    let (sink, source) = batch_channel(
        BatchLimits {
            in_flight: 1,
            max_weight: 1,
        },
        Arc::new(|| {}),
    );
    let slow = SlowSink {
        batches: BatchingSink::new(sink),
        callbacks,
    };
    let wait_for = |path: &Path| {
        let deadline = std::time::Instant::now() + limit;
        while !path.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        path.exists()
    };
    // Close output before the connection breaks so only TERM stops the job.
    let early = host.dir.join("termed-early");
    let job = host.job(&format!(
        "trap 'echo term > {early}; exit 1' TERM; printf x; exec >/dev/null; i=0; \
         while test $i -lt 1500; do sleep 0.02; i=$((i+1)); done",
        early = early.display()
    ));
    let handle = jobs.spawn(job, Box::new(slow));
    let pid = rt.block_on(handle.started()).expect("the relay started");
    let result = control
        .block_on(local.run(shell(&format!("kill -9 {pid}"))))
        .expect("kill");
    assert!(result.exit.success());
    let diagnostic = received.recv_timeout(limit).expect("lost connection");
    assert!(!handle.is_done());
    // TERM must reach the host while the first byte still blocks the diagnostic.
    assert!(wait_for(&early), "the TERM waited for the consumer");
    let first = source.take().expect("the pending byte");
    assert_eq!(first.chunks()[0].bytes, "x");
    drop(first);
    let footer = received.recv_timeout(limit).expect("exit");
    let message = source.take().expect("the diagnostic");
    assert_eq!(message.chunks()[0].stream, OutputStream::Stderr);
    assert!(!message.chunks()[0].bytes.is_empty());
    drop(message);
    let exit = rt.block_on(handle.exited());
    assert_eq!(exit.status, ExitStatus::Code(255));
    assert_eq!(source.take().expect("footer").exit(), Some(exit));
    assert_ne!(diagnostic, worker);
    assert_ne!(footer, worker);
}

fn check_lost_first_reply(rt: &tokio::runtime::Runtime, jobs: &Jobs, host: &Host) {
    register_method(Method {
        name: "losingprog",
        reach: Reach::Program(&LOSING),
        default_user: None,
    });
    let wrote = host.dir.join("wrote");
    let mut spec = host.job(&format!("echo done > {}", wrote.display()));
    spec.cwd = PathBuf::from(format!("/losingprog:box:{}", host.dir.display()));
    let record = Record::default();
    let handle = jobs.spawn(spec, record.sink());
    let exit = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(20), handle.exited()).await })
        .expect("the job ends");
    let output = record.output();
    assert!(wrote.exists(), "the host ran the job: {exit:?} {output}");
    assert_eq!(exit.status, ExitStatus::Code(255), "{output}");
    assert!(!output.is_empty());
    let started = rt.block_on(handle.started());
    assert!(
        matches!(started, Err(JobError::Unconfirmed { .. })),
        "{started:?}"
    );

    // Cancelled after the request went out, before the host's first reply: the job may have run.
    let (ran_marker, stop) = (
        host.dir.join("ran-before-cancel"),
        host.dir.join("stop-cancelled"),
    );
    let mut spec = host.job(&format!(
        "echo ran > {ran}; i=0; while test ! -f {stop} && test $i -lt 1500; do sleep 0.02; i=$((i+1)); done",
        ran = ran_marker.display(),
        stop = stop.display()
    ));
    spec.cwd = PathBuf::from(format!("/losingprog:box:{}", host.dir.display()));
    let cancel = CancelToken::detached();
    spec.cancel = cancel.clone();
    let handle = jobs.spawn(spec, Record::default().sink());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ran_marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ran_marker.exists(), "the host runs the job");
    cancel.cancel();
    let exit = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(30), handle.exited()).await })
        .expect("the cancelled job ends");
    std::fs::write(&stop, "").expect("stop the host's job");
    assert_ne!(exit, ExitInfo::NOT_STARTED);
    let started = rt.block_on(handle.started());
    assert!(
        matches!(
            started,
            Err(JobError::Unconfirmed {
                kind: ned_base::ErrorKind::Cancelled,
                ..
            })
        ),
        "{started:?}"
    );
}

fn check_overlapping_ends(rt: &tokio::runtime::Runtime, jobs: &Jobs, host: &Host) {
    let wait = |file: &Path| {
        format!(
            "i=0; while test ! -f {} && test $i -lt 1500; do sleep 0.02; i=$((i+1)); done",
            file.display()
        )
    };
    let (go, release) = (host.dir.join("go-overlap"), host.dir.join("release-overlap"));
    let first = jobs.spawn(
        host.job(&format!("{}; printf first", wait(&go))),
        Record::default().sink(),
    );
    // Make the first reader occupy the last blocking thread before the second queues.
    let started = rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), first.started()).await });
    assert!(matches!(started, Ok(Ok(_))), "the first job runs: {started:?}");
    let second = jobs.spawn(host.job(&wait(&release)), Record::default().sink());
    // With its host's command known, the second job asks for its reader's thread without awaiting
    // anything else.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while second.remote_program().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        second.remote_program().is_some(),
        "the second job reaches its relay"
    );
    std::fs::write(&go, "").expect("let the first job end");
    let ended = rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), first.exited()).await });
    std::fs::write(&release, "").expect("release the second job");
    assert_eq!(ended.expect("the first job ends").status, ExitStatus::Code(0));
    let ended = rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), second.exited()).await });
    assert_eq!(ended.expect("the second job ends").status, ExitStatus::Code(0));
}

#[test]
fn short_jobs_run_through_the_relays() {
    if !ned_platform::test_tools::unix_only("Its program is a shell script run as a program.") {
        return;
    }
    // Cancellation must reach the host while a relay reader holds the last blocking thread.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("a runtime");
    let jobs = support::jobs(&rt);
    let host = Host::new(&rt);

    // Without `setsid` on the host, relays can't stream jobs.
    let streams = std::process::Command::new("sh")
        .args(["-c", "command -v setsid"])
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let mut spec = host.job("tr a-z A-Z");
    spec.io = JobIo::Pipes {
        stdin: true,
        stdout: Capture::Stream,
        stderr: Capture::Stream,
    };
    spec.input = Some(tokio_util::bytes::Bytes::from_static(b"piped in\n"));
    assert_eq!(
        ran(&rt, &jobs, spec),
        ("PIPED IN\n".to_owned(), ExitStatus::Code(0))
    );
    if !streams {
        return;
    }

    check_compile_stop(&rt, &jobs, &host);
    check_debug(&rt, &host);
    check_lost_connection(&host, &rt, &jobs);
    check_overlapping_ends(&rt, &jobs, &host);
    check_lost_first_reply(&rt, &jobs, &host);

    for (policy, signal) in [(KillPolicy::terminal(), 1), (KillPolicy::git_write(), 2)] {
        let cancel = CancelToken::detached();
        let mut spec = host.job("printf started; exec sleep 30");
        spec.cancel = cancel.clone();
        spec.kill = policy;
        let record = Record::default();
        let handle = jobs.spawn(spec, record.sink());
        assert!(record.wait_for("started", Duration::from_secs(10)));
        cancel.cancel();
        let exit = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), handle.exited()).await })
            .expect("the cancelled job ends");
        assert_eq!(exit.status, ExitStatus::Signal(signal), "{exit:?}");
        assert_eq!(ran(&rt, &jobs, host.job("printf after")).0, "after");
    }

    // A job that may prompt (a session of its own) still starts the program.
    let starts = host.starts();
    let mut spec = host.job("printf own");
    spec.session = ned_proc::Session::New;
    assert_eq!(ran(&rt, &jobs, spec).0, "own");
    assert_eq!(host.starts(), starts + 1, "a program of its own");
}
