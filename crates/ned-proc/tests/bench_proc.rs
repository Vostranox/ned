// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Windows pseudoconsoles transmit screen changes. NULs draw nothing, and text can gain
//! carriage returns and control sequences.

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Instant;

use ned_base::budget::bench_report;
use ned_platform::audit::{Audit, AuditError, current_tid};
use ned_proc::{ExitInfo, ExitStatus, JobSpec, OutputBatch, OutputSink, Session};
use support::{Record, jobs, pty_shell, runtime, shell};

const PTY_BYTES: u64 = 256 << 20;

const RSS: usize = 2 << 30;

const SPAWNS: usize = 15;

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

struct Count(Arc<AtomicU64>);

impl OutputSink for Count {
    fn batch(&mut self, batch: OutputBatch) {
        self.0.fetch_add(batch.bytes.len() as u64, Ordering::Relaxed);
    }

    fn exited(&mut self, _info: &ExitInfo) {}
}

#[test]
#[ignore = "bench: cargo xtask bench --report B13"]
fn b13_pty_throughput() {
    let rt = runtime();
    let jobs = jobs(&rt);
    let mut rates = Vec::new();
    for _ in 0..3 {
        let counted = Arc::new(AtomicU64::new(0));
        let spec = pty_shell(&flood());
        let handle = jobs.spawn(spec, Box::new(Count(Arc::clone(&counted))));
        rt.block_on(handle.started()).expect("starts");
        let began = Instant::now();
        let exit = rt.block_on(handle.exited());
        let took = began.elapsed().as_secs_f64();
        assert_eq!(exit.status, ExitStatus::Code(0));
        let arrived = counted.load(Ordering::Relaxed);
        if ned_platform::RUNNING_ON_WINDOWS {
            assert!(
                arrived >= PTY_BYTES,
                "every byte arrived: {arrived} of {PTY_BYTES}"
            );
        } else {
            assert_eq!(arrived, PTY_BYTES, "every byte arrived");
        }
        rates.push(PTY_BYTES as f64 / f64::from(1 << 20) / took);
    }
    println!("PTY actor: {rates:.0?} MiB/s");
    bench_report("B13", "pty_throughput", median(rates), "MiB/s");
}

fn flood() -> String {
    if ned_platform::RUNNING_ON_WINDOWS {
        // Writes of 1 MiB, each 16 384 lines of 63 letters and a newline.
        let writes = PTY_BYTES >> 20;
        format!("perl -e '$| = 1; my $b = ((\"x\" x 63) . \"\\n\") x 16384; print $b for 1..{writes}'")
    } else {
        format!("head -c {PTY_BYTES} /dev/zero")
    }
}

static COUNTED: [AtomicI32; 8] = [const { AtomicI32::new(0) }; 8];

fn count(tid: i32) {
    let _ = COUNTED.iter().any(|slot| {
        slot.compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    });
}

fn counted(tid: i32) -> bool {
    COUNTED.iter().any(|slot| slot.load(Ordering::SeqCst) == tid)
}

#[test]
#[ignore = "bench: cargo xtask bench --report B34"]
fn b34_forks_on_core_or_workers() {
    // Only ned-spawn should create processes, so the count on these threads must be zero.
    count(current_tid());
    let audit = match Audit::install(Arc::new(counted)) {
        Ok(audit) => audit,
        Err(AuditError::Unsupported) => {
            println!(
                "B34 forks_on_core_or_workers: not measured: {}",
                AuditError::Unsupported
            );
            return;
        }
        Err(err) => panic!("the audit installs: {err}"),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .on_thread_start(|| count(current_tid()))
        .enable_all()
        .build()
        .expect("a runtime");
    let jobs = jobs(&rt);
    for spec in [
        shell("exit 0"),
        JobSpec {
            session: Session::New,
            ..shell("exit 0")
        },
        pty_shell("exit 0"),
    ] {
        for _ in 0..5 {
            let handle = jobs.spawn(spec.clone(), Record::default().sink());
            assert_eq!(rt.block_on(handle.exited()).status, ExitStatus::Code(0));
        }
    }
    let forks = audit
        .violations()
        .iter()
        .filter(|v| ["clone", "clone3", "fork", "vfork", "execve", "execveat"].contains(&v.syscall))
        .count();
    println!("process-creating syscalls on the caller and the workers: {forks}");
    bench_report("B34", "forks_on_core_or_workers", forks as f64, "forks");
}

#[test]
#[ignore = "bench: cargo xtask bench --report B34"]
fn b34_spawn_latency_2gb() {
    let mut memory = vec![0_u8; RSS];
    // Touch every page, so the 2 GiB are resident and a fork has to copy their page tables.
    for page in memory.chunks_mut(4096) {
        page[0] = 1;
    }
    let rt = runtime();
    let jobs = jobs(&rt);
    let latency = |spec: &JobSpec| {
        let mut samples = Vec::new();
        for _ in 0..SPAWNS {
            let began = Instant::now();
            let handle = jobs.spawn(spec.clone(), Record::default().sink());
            rt.block_on(handle.started()).expect("starts");
            samples.push(began.elapsed().as_secs_f64() * 1e3);
            rt.block_on(handle.exited());
        }
        median(samples)
    };
    let pipes = latency(&shell("exit 0"));
    let pty = latency(&pty_shell("exit 0"));
    println!(
        "spawn latency with {} MiB resident: pipes {pipes:.3} ms, PTY {pty:.3} ms (posix_spawn, a new session)",
        RSS >> 20
    );
    assert!(memory.iter().step_by(4096).all(|b| *b == 1), "still resident");
    bench_report("B34", "spawn_latency_2gb", pipes.max(pty), "ms");
}
