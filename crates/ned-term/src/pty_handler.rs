// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The PTY actor feeds output and answers queries ahead of queued input.
//! The actor can wait indefinitely for output, so upkeep runs on the services runtime's blocking pool.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ned_core::event::kinds::EventKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::term::RESIZED;
use ned_core::value::{Handle, Value};
use ned_core::{CmdError, Cx};
use ned_platform::proc::share_drive;
use ned_platform::remote::names;
use ned_proc::{ExitInfo, OutputBatch, OutputSink, PtySize};
use ned_vt::{
    Backend, CompressionActivity, CompressionPacer, Effects, PAGE_ROWS, TermSize, TerminalBackend, VtError,
    parse_cwd,
};
use parking_lot::FairMutex;
use tokio::sync::Semaphore;

use crate::lifecycle;
use crate::manager;
use crate::record::{Outgoing, TermEvent, TerminalShared};

/// Reflow alone took about one frame for 20 000 compressed rows of 160 columns (≈ 14 ms).
pub const RESTORE_ROWS: u64 = 20_000;

pub const RESIZE_QUIET: Duration = Duration::from_millis(50);

pub const UPKEEP_PERMITS: usize = 4;

static PERMITS: Semaphore = Semaphore::const_new(UPKEEP_PERMITS);

const IDLE: u8 = 0;
const READY: u8 = 1;
const DEBOUNCING: u8 = 2;

pub(crate) struct PtySink {
    shared: Arc<TerminalShared>,
    fresh_screen: bool,
    effects: Effects,
    start_error: Option<String>,
    plain_prompt: bool,
    items: Vec<Outgoing>,
    dir: PathBuf,
    /// Only the host can validate remote paths.
    remote: bool,
}

impl PtySink {
    pub(crate) fn new(
        shared: Arc<TerminalShared>,
        cwd: &Path,
        fresh_screen: bool,
        plain_prompt: bool,
    ) -> PtySink {
        PtySink {
            shared,
            fresh_screen,
            effects: Effects::default(),
            start_error: None,
            plain_prompt,
            items: Vec::new(),
            dir: cwd.to_path_buf(),
            remote: ned_platform::fs::ssh::is_remote(cwd),
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> (CompressionActivity, u64) {
        let shared = &self.shared;
        let mut vt = shared.engine().lock();
        if shared.take_pending_input(&vt) {
            vt.observe_shell_input();
        }
        let hint = shared.feed_child(
            &mut vt,
            bytes,
            &mut self.effects,
            std::mem::take(&mut self.fresh_screen),
        );
        if let Some(mark) = self.effects.prompts.last()
            && let Some(command) = vt.last_shell_command()
        {
            self.items.push(Outgoing::Command(mark.command, command));
        }
        shared.publish_output(vt.input_modes(), hint);
        let content_seq = shared.finish_feed(&mut self.effects, &mut self.items);
        (vt.compression_activity(), content_seq)
    }

    fn deliver(&mut self, content_seq: u64) {
        if !self.effects.replies.is_empty() {
            self.shared.reply(&self.effects.replies);
            self.effects.replies.clear();
        }
        let effects = &mut self.effects;
        // Only a live read may trigger the restored input offer for plain sh. A resize or
        // restored history can advance the screen sequence before the shell produces any output.
        if std::mem::take(&mut self.plain_prompt) && effects.prompts.is_empty() {
            self.items.push(Outgoing::PlainPrompt);
        }
        if self.remote {
            if let Some(dir) = effects
                .cwds
                .last()
                .and_then(|raw| reported_directory(&self.dir, raw))
            {
                self.items
                    .push(Outgoing::Event(TermEvent::Cwd { dir, content_seq }));
            }
        } else if !effects.cwds.is_empty() {
            let dirs = effects
                .cwds
                .iter()
                .filter_map(|raw| reported_directory(&self.dir, raw))
                .collect();
            self.shared.check_directories(&mut self.items, dirs, content_seq);
        }
        if effects.bells > 0 {
            self.items.push(Outgoing::Event(TermEvent::Bell));
        }
        self.items.extend(
            effects
                .clipboard
                .drain(..)
                .map(|text| Outgoing::Clipboard(Arc::from(text))),
        );
        self.items.extend(effects.notifications.drain(..).map(|n| {
            Outgoing::Event(TermEvent::Notification {
                title: Arc::from(n.title),
                body: Arc::from(n.body),
            })
        }));
        self.items.extend(
            effects
                .prompts
                .drain(..)
                .map(|mark| Outgoing::Event(TermEvent::Prompt(mark))),
        );
        effects.clear();
        if self.items.is_empty() {
            self.shared.reschedule();
        } else {
            self.shared.push(&mut self.items);
        }
    }

    /// Feed the footer on the PTY thread so the core need not lock the engine on exit.
    fn footer(&mut self, info: &ExitInfo) {
        let line = self.start_error.take().unwrap_or_else(|| lifecycle::footer(info));
        let mut vt = self.shared.engine().lock();
        self.shared.feed_child(
            &mut vt,
            b"\r\n",
            &mut self.effects,
            std::mem::take(&mut self.fresh_screen),
        );
        self.shared.mark_footer(&mut vt);
        self.shared.feed_child(
            &mut vt,
            format!("\x1b[0m{line}\r\n").as_bytes(),
            &mut self.effects,
            false,
        );
        self.shared.redraw_on_exit();
        self.effects.clear();
        self.shared.changed();
    }
}

/// Any program can emit OSC 7. Reject other hosts before looking up paths.
/// Mapped drives are safe here because output cannot map one.
pub(crate) fn reported_directory(start: &Path, raw: &str) -> Option<PathBuf> {
    let reported = match crate::remote::host_prefix(start) {
        Some(prefix) => crate::remote::reported_dir(&prefix, raw)?,
        None => parse_cwd(raw, ned_platform::host_name())?,
    };
    names::stays_on_host(&reported, start).then(|| share_drive::share_path(&reported).unwrap_or(reported))
}

impl OutputSink for PtySink {
    fn start_failed(&mut self, error: &ned_proc::JobError) {
        self.start_error = Some(ned_proc::output::launch_reason(error));
    }

    fn batch(&mut self, batch: OutputBatch) {
        self.shared.feed_queued_first();
        let now = Instant::now();
        let (activity, content_seq) = self.feed(&batch.bytes);
        self.deliver(content_seq);
        // A reflow can hold this lock across many pages. Keep draining the PTY.
        if let Some(mut upkeep) = self.shared.upkeep.try_lock() {
            upkeep.compress(&self.shared, activity, now);
        }
        self.shared.wake_ui();
    }

    fn exited(&mut self, info: &ExitInfo) {
        self.shared.feed_queued_first();
        self.footer(info);
        self.shared.set_exited();
        self.items.push(Outgoing::Event(TermEvent::Exited(*info)));
        self.shared.push(&mut self.items);
        self.shared.wake_ui();
    }
}

#[derive(Debug, Default)]
pub(crate) struct Upkeep {
    pacer: CompressionPacer,
    armed: Option<(Instant, tokio::task::AbortHandle)>,
}

impl Upkeep {
    fn compress(&mut self, shared: &Arc<TerminalShared>, activity: CompressionActivity, now: Instant) {
        if self.pacer.due(activity, now) {
            let mut vt = shared.engine().lock();
            self.pacer.step(now, || vt.compress_step());
        }
        let Some(at) = self.pacer.next_step() else {
            return;
        };
        if self.armed.as_ref().is_none_or(|(armed, _)| at < *armed) {
            if let Some((_, previous)) = self.armed.take() {
                previous.abort();
            }
            let term = Arc::clone(shared);
            let timer = shared.links.rt.spawn(async move {
                tokio::time::sleep_until(at.into()).await;
                run_upkeep(term, Wake::Timer(at)).await;
            });
            self.armed = Some((at, timer.abort_handle()));
        }
    }
}

/// Queue work without waiting for a reflow to release the upkeep lock.
#[derive(Debug)]
pub(crate) struct UpkeepQueue {
    origin: Instant,
    now: AtomicBool,
    resize: AtomicU8,
    /// Nanoseconds since `origin` plus one. Zero means no resize yet.
    posted: AtomicU64,
}

impl UpkeepQueue {
    pub(crate) fn new(origin: Instant) -> UpkeepQueue {
        UpkeepQueue {
            origin,
            now: AtomicBool::new(false),
            resize: AtomicU8::new(IDLE),
            posted: AtomicU64::new(0),
        }
    }

    fn stamp(&self, at: Instant) -> u64 {
        let nanos = at.saturating_duration_since(self.origin).as_nanos();
        u64::try_from(nanos).unwrap_or(u64::MAX - 1) + 1
    }

    /// Update the timestamp even when a pending resize will pick up the new size.
    fn post(&self, now: Instant) -> Option<u8> {
        let previous = self.posted.swap(self.stamp(now), Ordering::AcqRel);
        let quiet = previous == 0 || now >= self.origin + Duration::from_nanos(previous - 1) + RESIZE_QUIET;
        let wait = if quiet { READY } else { DEBOUNCING };
        self.resize
            .compare_exchange(IDLE, wait, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then_some(wait)
    }

    /// Once ready, a resize stays ready even if a newer size arrives while waiting for a permit.
    fn settle_resize(&self, now: Instant) -> Option<Instant> {
        let posted = self.posted.load(Ordering::Acquire);
        let at = self.origin + Duration::from_nanos(posted.saturating_sub(1)) + RESIZE_QUIET;
        if now < at {
            return Some(at);
        }
        self.resize.store(READY, Ordering::Release);
        None
    }

    fn take_resize(&self) -> bool {
        self.resize
            .compare_exchange(READY, IDLE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Debounce a drag to avoid a reflow and, on Unix, a SIGWINCH per frame.
pub(crate) fn resize_posted(shared: &Arc<TerminalShared>) {
    let Some(wait) = shared.queue.post(Instant::now()) else {
        return;
    };
    let shared = Arc::clone(shared);
    shared.links.rt.clone().spawn(async move {
        if wait == DEBOUNCING {
            while let Some(at) = shared.queue.settle_resize(Instant::now()) {
                tokio::time::sleep_until(at.into()).await;
            }
        }
        run_upkeep(shared, Wake::Resize).await;
    });
}

enum Wake {
    Resize,
    Read,
    Timer(Instant),
}

async fn run_upkeep(shared: Arc<TerminalShared>, wake: Wake) {
    let Ok(permit) = PERMITS.acquire().await else {
        return;
    };
    let rt = shared.links.rt.clone();
    // The permit stays with the blocking task even if the caller stops waiting.
    let term = Arc::clone(&shared);
    let worker = rt.spawn_blocking(move || {
        upkeep(&term, wake);
        drop(permit);
    });
    report_upkeep(shared.id(), worker.await);
}

fn report_upkeep(term: ned_base::TermId, result: Result<(), tokio::task::JoinError>) {
    if let Err(err) = result
        && err.is_panic()
    {
        tracing::warn!(target: "ned_term", ?term, %err, "terminal upkeep failed");
    }
}

/// Reads can restore compressed pages even when no more output will trigger compression.
pub fn after_reads(shared: &Arc<TerminalShared>) {
    if !shared.queue.now.swap(true, Ordering::AcqRel) {
        shared.links.rt.spawn(run_upkeep(Arc::clone(shared), Wake::Read));
    }
}

fn upkeep(shared: &Arc<TerminalShared>, wake: Wake) {
    let mut upkeep = shared.upkeep.lock();
    match wake {
        Wake::Read => shared.queue.now.store(false, Ordering::Release),
        Wake::Timer(at) if upkeep.armed.as_ref().is_some_and(|(due, _)| *due == at) => upkeep.armed = None,
        Wake::Timer(_) => return,
        Wake::Resize => {
            if shared.queue.take_resize()
                && let Some(size) = shared.resize_slot().take()
            {
                resize(shared, size);
            }
        }
    }
    let now = Instant::now();
    let activity = shared.with_backend(|vt| {
        shared.release_pending(vt);
        vt.compression_activity()
    });
    upkeep.compress(shared, activity, now);
}

#[doc(hidden)]
pub fn resize_now(shared: &Arc<TerminalShared>, size: TermSize) -> Option<Reflow> {
    let _upkeep = shared.upkeep.lock();
    resize(shared, size)
}

/// Resize the engine first so the program redraws at the new size.
fn resize(shared: &Arc<TerminalShared>, size: TermSize) -> Option<Reflow> {
    if shared.size() == size {
        return None;
    }
    let mut effects = Effects::default();
    // Dropped after the hold: the last reference to the text takes the engine's lock.
    let text = shared.text();
    let reflow = match &text {
        Some(text) => reflow_with(shared.engine(), || text.resize(size, &mut effects)),
        None => reflow_bounded(shared.engine(), size, &mut effects)
            .inspect(|reflow| shared.note_pulled_back(reflow.pulled_back)),
    };
    let reflow = match reflow {
        Ok(reflow) => reflow,
        Err(err) => {
            shared.resize_failed(size);
            tracing::warn!(target: "ned_term", %err, "a terminal could not be resized");
            return None;
        }
    };
    shared.with_backend(|vt| shared.publish_output(vt.input_modes(), ned_vt::RedrawHint::default()));
    if reflow.restore_incomplete {
        tracing::warn!(target: "ned_term", term = ?shared.id(), hold = ?reflow.reflow, "resize after incomplete scrollback restoration");
    }
    shared.set_size(size);
    shared.changed();
    shared.reply(&effects.replies);
    if let Some(job) = shared.job_handle() {
        job.resize(pty_size(size));
    }
    shared.reschedule();
    shared.wake_ui();
    Some(reflow)
}

pub(crate) fn pty_size(size: TermSize) -> PtySize {
    let px = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
    PtySize::of_cells(size.cols, size.rows, px(size.cell_width), px(size.cell_height))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reflow {
    pub restore_reads: u32,
    /// A read can fail or the PTY can prune the remaining rows before reflow.
    pub restore_incomplete: bool,
    /// Time before requesting the reflow lock, including lock waits during restoration.
    pub restore: Duration,
    pub longest_restore_hold: Duration,
    pub reflow: Duration,
    /// The decrease in history estimates how many rows became writable again.
    pub pulled_back: u64,
}

/// Restore one page per lock hold so the UI and PTY can run between reads.
/// Reflow can restore any remaining pages itself.
pub fn reflow_bounded(
    vt: &FairMutex<Backend>,
    size: TermSize,
    effects: &mut Effects,
) -> Result<Reflow, VtError> {
    reflow_with(vt, || resize_engine(vt, size, effects))
}

fn reflow_with(
    vt: &FairMutex<Backend>,
    resize: impl FnOnce() -> Result<(Duration, u64), VtError>,
) -> Result<Reflow, VtError> {
    let started = Instant::now();
    let total = vt.lock().scrollbar().total;
    reflow_snapshot(vt, resize, total, started)
}

fn resize_engine(
    vt: &FairMutex<Backend>,
    size: TermSize,
    effects: &mut Effects,
) -> Result<(Duration, u64), VtError> {
    let mut t = vt.lock();
    let history = |t: &Backend| t.scrollbar().total.saturating_sub(u64::from(t.size().rows));
    let before = history(&t);
    let hold = Instant::now();
    t.resize(size, effects)?;
    Ok((hold.elapsed(), before.saturating_sub(history(&t))))
}

/// The PTY can prune or clear rows after the initial snapshot and between page reads.
fn reflow_snapshot(
    vt: &FairMutex<Backend>,
    resize: impl FnOnce() -> Result<(Duration, u64), VtError>,
    total: u64,
    started: Instant,
) -> Result<Reflow, VtError> {
    let mut report = Reflow::default();
    if total > RESTORE_ROWS {
        let mut facts = Vec::new();
        let mut row = 0;
        while row < total {
            let read = {
                let t = vt.lock();
                let hold = Instant::now();
                let start = crate::text::clamp_row(row);
                let read = t.read_row_facts(start..start.saturating_add(PAGE_ROWS), &mut facts);
                report.longest_restore_hold = report.longest_restore_hold.max(hold.elapsed());
                read
            };
            facts.clear();
            match read {
                Ok(rows) if rows > 0 => {
                    row += u64::from(rows);
                    report.restore_reads += 1;
                }
                _ => {
                    report.restore_incomplete = true;
                    break;
                }
            }
        }
    }
    report.restore = started.elapsed();
    (report.reflow, report.pulled_back) = resize()?;
    Ok(report)
}

fn resized(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let [
        Value::Handle(Handle::Buffer(buffer)),
        Value::Handle(Handle::View(view)),
        Value::Int(cols),
        Value::Int(rows),
        Value::Int(cell_w),
        Value::Int(cell_h),
    ] = args
    else {
        return Ok(Value::Nil);
    };
    let cells = |n: i64| u16::try_from(n).unwrap_or(u16::MAX);
    let pixels = |n: i64| u32::try_from(n).unwrap_or(0);
    let ed = cx.editor();
    let size = TermSize::new(cells(*cols), cells(*rows), pixels(*cell_w), pixels(*cell_h));
    manager::note_grid(ed, *buffer, *view, size);
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::text::on_terminals(reg, EventKind::Feature(Arc::from(RESIZED)), true, resized);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unrelated_worker_does_not_disarm_an_upkeep_or_claim_a_read() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        let term = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        let due = Instant::now() + Duration::from_secs(1);
        let timer = rt.spawn(std::future::pending::<()>());
        term.upkeep.lock().armed = Some((due, timer.abort_handle()));
        term.queue.now.store(true, Ordering::Release);
        upkeep(&term, Wake::Resize);
        assert!(term.queue.now.load(Ordering::Acquire));
        assert_eq!(term.upkeep.lock().armed.as_ref().map(|(at, _)| *at), Some(due));
        upkeep(&term, Wake::Read);
        assert!(!term.queue.now.load(Ordering::Acquire));
        assert!(term.upkeep.lock().armed.is_some());
        upkeep(&term, Wake::Timer(due));
        assert!(term.upkeep.lock().armed.is_none());
    }
}
