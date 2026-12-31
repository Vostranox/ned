// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a bench stops at its first broken expectation")]

mod common;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use common::TestCore;
use futures_util::future::BoxFuture;
use ned_base::budget::bench_report;
use ned_base::{BufferId, CancelToken, CommandId, CpuPool, FaceId, NamespaceId, Prio, ViewId};
use ned_core::command::dispatch::{ResolvedCall, dispatch};
use ned_core::command::{
    Args, CmdError, CmdResult, CommandDef, DelSel, Handler, Invocation, InvokeOrigin, Prefix,
};
use ned_core::cx::Cx;
use ned_core::edit::commit::commit_buffer;
use ned_core::files::FileBinding;
use ned_core::files::save::{Saved, save};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::select::{SelCx, run_each};
use ned_display::{InputOrigin, KeySeq};
use ned_platform::fs::{Bytes, DirEntry, Expect, FileId, How, SaveRequest, SavedFile, Stat, Vfs};
use ned_text::{
    ChangeSet, DecorKind, DecorScope, Decoration, Gravity, PreparedChange, RegionState, Selection,
    SelectionSet, SpanKeys, SpanPatch, SpanProps, Text,
};
use smallvec::SmallVec;
use tokio::task::LocalSet;
use xxhash_rust::xxh3::xxh3_128;

const SIZE: usize = 50 * 1024 * 1024;

const CURSORS: usize = 1_000;

const RUNS: usize = 21;

fn big_text() -> String {
    let line = "    for (int i = 0; i < count; i++) { total += values[i] * weights[i]; }\n";
    line.repeat(SIZE / line.len())
}

fn filled(t: &TestCore, text: String) -> (BufferId, ViewId) {
    let (b, view) = (t.scratch(), t.window());
    t.core
        .update(|cx| {
            cx.edit(b).expect("writable").insert(0, &text).expect("empty");
            commit_buffer(cx, b);
        })
        .expect("free");
    (b, view)
}

fn command(t: &TestCore, delsel: Option<DelSel>) -> CommandId {
    fn noop(_: &mut SelCx<'_, '_>, _: &Args) -> CmdResult {
        Ok(())
    }
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("bench");
            Registrar::new(ed, unit, OwnerClass::User)
                .command(CommandDef {
                    delsel,
                    ..CommandDef::anywhere("bench.type", "Type at every cursor.", Handler::Each(noop))
                })
                .expect("registers")
        })
        .expect("free")
}

fn invocation(cx: &mut Cx<'_>, command: CommandId, view: ViewId) -> Invocation {
    let ed = cx.editor();
    Invocation {
        id: ed.cmdloop.new_invocation(),
        command,
        frame: ed.focused_frame().expect("a frame"),
        view,
        buffer: ed.views[view].buffer,
        prompt: None,
        prefix: Prefix::None,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Key,
        last: None,
        shift_translated: false,
        cancel: CancelToken::detached(),
        press: None,
        typed: false,
    }
}

fn median(mut runs: Vec<Duration>) -> Duration {
    runs.sort();
    runs[runs.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn place(t: &TestCore, view: ViewId, sels: &[Selection], region: RegionState) {
    t.core
        .update(|cx| {
            let set = &mut cx.editor().views[view].sels;
            *set = SelectionSet::new(sels[0].head);
            set.set(0, sels[0]);
            set.extend(sels[1..].iter().copied());
            set.set_region(region);
        })
        .expect("free");
}

fn carets(len: usize) -> Vec<Selection> {
    let step = len / CURSORS;
    (0..CURSORS).map(|i| Selection::at(i * step)).collect()
}

fn key(t: &TestCore, b: BufferId, view: ViewId, command: CommandId, typing: bool, span: bool) -> Duration {
    t.core
        .update(|cx| {
            let inv = invocation(cx, command, view);
            let started = Instant::now();
            run_each(cx, &inv, |s| {
                if !typing {
                    let head = s.selection().head;
                    return s
                        .delete(head - 1..head)
                        .map(drop)
                        .map_err(|e| CmdError::user(e.to_string()));
                }
                let at = s.selection().head;
                s.insert("x").map_err(|e| CmdError::user(e.to_string()))?;
                if span {
                    let b = s.buffer();
                    let face = SpanPatch {
                        keys: SpanKeys::FACE,
                        props: SpanProps {
                            face: Some(FaceId(1)),
                            ..SpanProps::default()
                        },
                    };
                    let mut tx = s.cx().edit(b).map_err(|e| CmdError::user(e.to_string()))?;
                    tx.set_span(at..at + 1, face)
                        .map_err(|e| CmdError::user(e.to_string()))?;
                }
                Ok(())
            })
            .expect("every cursor edits");
            commit_buffer(cx, b);
            started.elapsed()
        })
        .expect("free")
}

#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_cursors_1000_per_key() {
    let t = TestCore::new();
    let text = big_text();
    let len = text.len();
    let (b, view) = filled(&t, text);
    let command = command(&t, None);
    place(&t, view, &carets(len), RegionState::Inactive);
    let runs: Vec<Duration> = (0..RUNS)
        .map(|i| key(&t, b, view, command, i % 2 == 0, false))
        .collect();
    assert_eq!(
        t.core.read(|r| r.editor().views[view].sels.len()).expect("free"),
        CURSORS
    );
    bench_report("B9", "cursors_1000_per_key", ms(median(runs)), "ms");
}

/// Delete-selection and insertion share a start so the pending run can record one replacement.
#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_cursors_1000_regions_per_key() {
    let t = TestCore::new();
    let text = big_text();
    let len = text.len();
    let (b, view) = filled(&t, text);
    let command = command(&t, Some(DelSel::Replace));
    let regions: Vec<Selection> = carets(len)
        .into_iter()
        .map(|s| Selection {
            head: s.head + 1,
            mark: Some(s.head),
            goal: None,
        })
        .collect();
    let runs: Vec<Duration> = (0..RUNS)
        .map(|_| {
            place(&t, view, &regions, RegionState::Active);
            key(&t, b, view, command, true, false)
        })
        .collect();
    let after = t
        .core
        .read(|r| r.editor().buffers.get(b).expect("scratch").text().len())
        .expect("free");
    assert_eq!(after, len, "every region was replaced by one character");
    bench_report("B9", "cursors_1000_regions_per_key", ms(median(runs)), "ms");
}

/// These inactive marks prevent the executor from shifting all marks together.
#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_cursors_1000_marks_per_key() {
    let t = TestCore::new();
    let text = big_text();
    let len = text.len();
    let (b, view) = filled(&t, text);
    let command = command(&t, None);
    let heads = carets(len);
    let marked: Vec<Selection> = (0..CURSORS)
        .map(|i| {
            let mark = match i {
                0 => len,
                i if i == CURSORS - 1 => 0,
                i => heads[i - 1].head,
            };
            Selection {
                head: heads[i].head,
                mark: Some(mark),
                goal: None,
            }
        })
        .collect();
    place(&t, view, &marked, RegionState::Inactive);
    let runs: Vec<Duration> = (0..RUNS)
        .map(|i| key(&t, b, view, command, i % 2 == 0, false))
        .collect();
    assert_eq!(
        t.core.read(|r| r.editor().views[view].sels.len()).expect("free"),
        CURSORS
    );
    bench_report("B9", "cursors_1000_marks_per_key", ms(median(runs)), "ms");
}

/// Each span change flushes. The commit must map each span back to the original text.
#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_cursors_1000_spans_per_key() {
    let t = TestCore::new();
    let text = big_text();
    let len = text.len();
    let (b, view) = filled(&t, text);
    let command = command(&t, None);
    place(&t, view, &carets(len), RegionState::Inactive);
    let runs: Vec<Duration> = (0..RUNS)
        .map(|i| key(&t, b, view, command, i % 2 == 0, true))
        .collect();
    bench_report("B9", "cursors_1000_spans_per_key", ms(median(runs)), "ms");
}

fn type_x(s: &mut SelCx<'_, '_>, _: &Args) -> CmdResult {
    s.insert("x").map_err(|e| CmdError::user(e.to_string()))
}

fn delete_back(s: &mut SelCx<'_, '_>, _: &Args) -> CmdResult {
    let head = s.selection().head;
    s.delete(head - 1..head)
        .map(drop)
        .map_err(|e| CmdError::user(e.to_string()))
}

/// Highlights hide no text, so `settle_view` skips per-head checks.
#[test]
#[ignore = "bench: cargo xtask bench --report B9"]
fn b9_cursors_1000_decor_per_key() {
    let t = TestCore::new();
    let text = big_text();
    let len = text.len();
    let (_, view) = filled(&t, text);
    let (typing, deleting) = t
        .core
        .update(|cx| {
            let ed = cx.editor();
            let unit = ed.units.open("bench.decor");
            let mut reg = Registrar::new(ed, unit, OwnerClass::User);
            let typing = reg
                .command(CommandDef::anywhere(
                    "bench.type_x",
                    "Type x.",
                    Handler::Each(type_x),
                ))
                .expect("registers");
            let deleting = reg
                .command(CommandDef::anywhere(
                    "bench.delete_back",
                    "Delete back.",
                    Handler::Each(delete_back),
                ))
                .expect("registers");
            (typing, deleting)
        })
        .expect("free");
    t.core
        .update(|cx| {
            let ed = cx.editor();
            let b = ed.views[view].buffer;
            ed.flush(b);
            let decor = ed.buffers.get_mut(b).expect("scratch").derived().decor;
            let step = len / 100_000;
            for i in 0..100_000 {
                let at = i * step + 7;
                decor.add(
                    NamespaceId(1),
                    decoration(at..at + 3, DecorKind::Highlight { face: FaceId(2) }),
                );
            }
        })
        .expect("free");
    place(&t, view, &carets(len), RegionState::Inactive);
    let frame = t
        .core
        .read(|r| r.editor().focused_frame().expect("a frame"))
        .expect("free");
    let local = LocalSet::new();
    let runs: Vec<Duration> = (0..RUNS)
        .map(|i| {
            let call = ResolvedCall {
                command: if i % 2 == 0 { typing } else { deleting },
                keys: KeySeq::Keys(SmallVec::new()),
                origin: InvokeOrigin::Key,
                input: InputOrigin::Interactive,
                args: Some(Args::default()),
                prefix: Some(Prefix::None),
                shift_translated: false,
                frame,
                view,
                press: None,
            };
            local.block_on(&t.rt, async {
                let started = Instant::now();
                dispatch(&t.core, call);
                started.elapsed()
            })
        })
        .collect();
    assert_eq!(
        t.core.read(|r| r.editor().views[view].sels.len()).expect("free"),
        CURSORS
    );
    bench_report("B9", "cursors_1000_decor_per_key", ms(median(runs)), "ms");
}

fn decoration(range: std::ops::Range<usize>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: false,
        data: None,
    }
}

/// The reload changes one line but shares no rope with the original.
#[test]
#[ignore = "bench: cargo xtask bench --report B30"]
fn b30_apply_prepared() {
    let t = TestCore::new();
    let (b, _) = filled(&t, big_text());
    let prepare = |t: &TestCore, edits: usize| {
        let (base, version) = t
            .core
            .read(|r| {
                let buf = r.editor().buffers.get(b).expect("scratch");
                (buf.text().clone(), buf.version())
            })
            .expect("free");
        let step = base.len() / edits;
        let mut builder = ChangeSet::builder(base.len());
        for i in 0..edits {
            let at = i * step;
            builder.replace(at..at + 4, "/**/");
        }
        PreparedChange::from_edits(&base, version, builder.build())
    };
    let apply = |t: &TestCore, p: PreparedChange| {
        t.core
            .update(|cx| {
                let started = Instant::now();
                cx.edit(b).expect("writable").apply_prepared(p).expect("fresh");
                commit_buffer(cx, b);
                started.elapsed()
            })
            .expect("free")
    };
    let mut worst = Duration::ZERO;
    for edits in [1_000, 1] {
        let runs: Vec<Duration> = (0..RUNS).map(|_| apply(&t, prepare(&t, edits))).collect();
        worst = worst.max(median(runs));
    }
    let reload = |t: &TestCore, i: usize| {
        let (base, version) = t
            .core
            .read(|r| {
                let buf = r.editor().buffers.get(b).expect("scratch");
                (buf.text().clone(), buf.version())
            })
            .expect("free");
        let mut text = base.slice(0..base.len()).to_string();
        let at = text.len() / 2;
        text.replace_range(at..at + 1, if i.is_multiple_of(2) { "#" } else { " " });
        PreparedChange::from_text(&base, version, Text::from(text.as_str()))
    };
    let runs: Vec<Duration> = (0..RELOADS).map(|i| apply(&t, reload(&t, i))).collect();
    worst = worst.max(median(runs));
    bench_report("B30", "apply_prepared", ms(worst), "ms");
}

/// Use fewer runs because each reload builds a fresh 50 MB rope.
const RELOADS: usize = 9;

/// Time the core's work only. The CPU pool builds the change and the rope.
#[test]
#[ignore = "bench: cargo xtask bench --report B30"]
fn b30_paste_core() {
    let t = TestCore::new();
    let (b, view) = filled(&t, big_text());
    let command = command(&t, Some(DelSel::Yank));
    let paste = "for (int i = 0; i < n; i++) { sum += i; }\n".repeat(8 * 1024 * 1024 / 42);
    let size = paste.len();
    t.core
        .update(|cx| ned_core::kill::kill_new(cx, ned_core::kill::KillEntry::text(paste.as_str())))
        .expect("free");
    let local = LocalSet::new();
    let runs: Vec<Duration> = (0..RUNS)
        .map(|_| {
            place(&t, view, &[Selection::at(1_000)], RegionState::Inactive);
            let inv = t.core.update(|cx| invocation(cx, command, view)).expect("free");
            let before = ned_platform::thread_cpu_time().expect("thread CPU time");
            local
                .block_on(&t.rt, ned_core::kill::yank(&t.core, &inv))
                .expect("yanks");
            t.core.update(|cx| commit_buffer(cx, b)).expect("free");
            let took = ned_platform::thread_cpu_time().expect("thread CPU time") - before;
            t.core
                .update(|cx| {
                    cx.edit(b)
                        .expect("writable")
                        .delete(1_000..1_000 + size)
                        .expect("the paste");
                    commit_buffer(cx, b);
                })
                .expect("free");
            took
        })
        .collect();
    bench_report("B30", "paste_core", ms(median(runs)), "ms");
}

/// Keep the bytes until the next write so the I/O worker frees them after the core drops its clone.
struct MemoryFs {
    cpu: CpuPool,
    file: Arc<Mutex<Option<(SavedFile, Bytes)>>>,
}

impl Vfs for MemoryFs {
    fn read(&self, _p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        Box::pin(async {
            let file = self.file.lock().expect("file");
            let (_, data) = file.as_ref().ok_or(io::ErrorKind::NotFound)?;
            Ok(data.clone())
        })
    }

    fn stat(&self, _p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        Box::pin(async {
            let file = self.file.lock().expect("file");
            let (saved, _) = file.as_ref().ok_or(io::ErrorKind::NotFound)?;
            Ok(saved.stat.clone())
        })
    }

    fn list_dir(&self, _p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn save(&self, _p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        let file = Arc::clone(&self.file);
        let (expect, expected_hash) = (request.expect, request.expected_hash);
        let job = self.cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let mut file = file.lock().expect("file");
            let old = file.as_ref().map(|(saved, _)| saved);
            assert_eq!(expect, Expect::of(old.map(|s| &s.stat)));
            assert_eq!(expected_hash, old.map(|s| s.hash));
            let ino = old.and_then(|s| s.stat.id).map_or(1, |id| id.ino + 1);
            let saved = SavedFile {
                stat: Stat {
                    id: Some(FileId { dev: 1, ino }),
                    mtime: Some(SystemTime::now()),
                    len: data.len() as u64,
                    ..Stat::default()
                },
                hash: xxh3_128(&data),
                how: if old.is_some() { How::Replace } else { How::Create },
                referent: None,
            };
            *file = Some((saved.clone(), data));
            saved
        });
        Box::pin(async move { Ok(job.await.expect("write")) })
    }
}

/// Measuring core CPU time excludes the workers' encoding and writes.
#[test]
#[ignore = "bench: cargo xtask bench --report B30"]
fn b30_save_core() {
    let t = TestCore::with_vfs(|cpu| {
        Arc::new(MemoryFs {
            cpu,
            file: Arc::default(),
        })
    });
    let (b, _) = filled(&t, big_text());
    t.core
        .update(|cx| {
            if let Some(buf) = cx.editor().buffers.get_mut(b) {
                buf.file = Some(FileBinding {
                    path: PathBuf::from("/bench/big.c"),
                    ..FileBinding::default()
                });
            }
        })
        .expect("free");
    let local = LocalSet::new();
    let token = CancelToken::detached();
    let runs: Vec<Duration> = (0..RUNS)
        .map(|i| {
            t.core
                .update(|cx| cx.edit(b).expect("writable").insert(i, "x").expect("inside"))
                .expect("free");
            let before = ned_platform::thread_cpu_time().expect("thread CPU time");
            let saved = local.block_on(&t.rt, save(&t.core, b, &token)).expect("saved");
            assert_eq!(saved, Saved::Written);
            ned_platform::thread_cpu_time().expect("thread CPU time") - before
        })
        .collect();
    bench_report("B30", "save_core", ms(median(runs)), "ms");
}
