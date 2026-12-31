// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared terminal state for the PTY actor, core and UI. The UI never waits for the engine
//! to draw a frame. A full input queue must leave a press down until its release can be queued.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use ned_base::{InputSeq, JobId, TermId};
use ned_core::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::term::TermWaker;
use ned_display::{
    CellFlags, CursorShape, Extracted, KeyInput, Logical, Mods, NamedKey, Rgba, TermCell, TermCursor,
    TermRows, TermSource,
};
use ned_proc::{ExitInfo, JobError, JobHandle};
use ned_vt::{
    Backend, Effects, FrameColors, FrameSink, KeyAction, KeyEncoder, KeyEncoding, KittyFlags, PromptKind,
    PromptMark, RenderBackend, RenderState, ResizeSlot, Rgb, RowClusters, Screen, Scroll, Scrollbar,
    SharedModes, TermSize, TerminalBackend, VtCell, VtCursor, VtInputModes, VtKey, VtMods,
};
use parking_lot::{FairMutex, Mutex, MutexGuard};
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;

use crate::pty_handler::{self, Upkeep, UpkeepQueue};
use crate::text::TermText;

pub const EFFECTS_INTERVAL: Duration = Duration::from_millis(16);

pub const OUTPUT_INTERVAL: Duration = Duration::from_millis(100);

/// Backpressure limits for a turn of the core. A single larger effect can always go by itself.
const MAX_EFFECTS: usize = 256;
const MAX_EFFECT_BYTES: usize = 1024 * 1024;

/// A filesystem lookup may stall on a disconnected mount. Bound how long
/// the whole batch of directory reports can hold ordered effects behind it.
const DIRECTORY_WAIT: Duration = Duration::from_millis(200);

/// Bound the redraw delay if the program never ends synchronized output.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// Longest wait for the read that repaints a cleared terminal.
const CLEAR_TIMEOUT: Duration = Duration::from_millis(4);

/// Maximum bytes of restored history per engine lock hold, matching the PTY actor's slices.
const FIRST_SLICE: usize = 16 * 1024;

#[derive(Clone, Debug)]
pub enum TermEvent {
    /// Screen changes are coalesced to at most one event per `OUTPUT_INTERVAL`.
    Output {
        content_seq: u64,
    },
    Title(Arc<str>),
    Progress(ned_vt::Progress),
    Cwd {
        dir: PathBuf,
        /// The feed that reported it, before any filesystem check.
        content_seq: u64,
    },
    Prompt(PromptMark),
    Bell,
    Notification {
        /// Empty for OSC 9.
        title: Arc<str>,
        body: Arc<str>,
    },
    Exited(ExitInfo),
}

#[derive(Clone, Debug)]
pub(crate) enum Outgoing {
    Event(TermEvent),
    /// First live output of a restored sh that has no startup file.
    PlainPrompt,
    /// Latest command and its OSC 133 number in this input batch.
    Command(u64, ned_vt::ShellCommand),
    Clipboard(Arc<str>),
}

impl Outgoing {
    /// Variable-size payloads. The event limit also bounds the queue's fixed storage.
    fn bytes(&self) -> usize {
        match self {
            Self::Clipboard(s) | Self::Event(TermEvent::Title(s)) => s.len(),
            Self::Event(TermEvent::Cwd { dir, .. }) => dir.as_os_str().len(),
            Self::Event(TermEvent::Notification { title, body }) => title.len() + body.len(),
            Self::Command(_, c) => {
                c.line.as_deref().map_or(0, str::len) + c.cwd.as_deref().map_or(0, str::len)
            }
            _ => 0,
        }
    }
}

pub(crate) type Drain = fn(&mut Cx<'_>, &Arc<TerminalShared>);

#[derive(Clone)]
pub(crate) struct Links {
    pub(crate) core: CoreSender,
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) waker: TermWaker,
    pub(crate) drain: Drain,
}

#[derive(Default)]
struct Outbox {
    /// Merged effects keep their original position in the queue.
    items: Vec<Outgoing>,
    bytes: usize,
    closed: bool,
    /// Pending local directories and their positions among the other effects.
    /// Only the newest valid report is delivered.
    checking: Vec<(usize, PathBuf, u64)>,
    check_until: Option<Instant>,
    /// Once ordered effects are released, only the latest directory still matters.
    late: Option<(PathBuf, u64)>,
    /// A timed-out stat may still own the worker. Never pile up blocked stats.
    checking_worker: bool,
    posted: Option<Instant>,
    drained: Option<Instant>,
    /// The `content_seq` of the last [`TermEvent::Output`].
    told: u64,
    told_at: Option<Instant>,
}

#[derive(Default)]
struct OscStatus {
    title: Option<(u64, Arc<str>)>,
    progress: Option<(u64, ned_vt::Progress)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Merges {
    Bell,
    Title,
    Progress,
    No,
}

impl Merges {
    fn of(item: &Outgoing) -> Merges {
        match item {
            Outgoing::Event(TermEvent::Bell) => Merges::Bell,
            Outgoing::Event(TermEvent::Title(_)) => Merges::Title,
            Outgoing::Event(TermEvent::Progress(_)) => Merges::Progress,
            _ => Merges::No,
        }
    }
}

impl Outbox {
    fn full(&self, bytes: usize) -> bool {
        let count = self.items.len() + self.checking.len();
        count > 0 && (count >= MAX_EFFECTS || self.bytes + bytes > MAX_EFFECT_BYTES)
    }

    fn ready(&self) -> usize {
        self.checking.first().map_or(self.items.len(), |(at, ..)| *at)
    }

    fn add_directory(&mut self, path: PathBuf, content_seq: u64) {
        self.late = None;
        if self.checking.is_empty() {
            self.check_until = Some(Instant::now() + DIRECTORY_WAIT);
        }
        self.bytes += path.as_os_str().len();
        self.checking.push((self.items.len(), path, content_seq));
    }

    fn release_directories(&mut self, now: Instant) {
        if self.check_until.is_some_and(|at| now >= at) {
            let latest = self.checking.pop();
            self.discard_directories();
            self.late = latest.map(|(_, path, seq)| (path, seq));
        }
    }

    fn discard_directories(&mut self) {
        self.late = None;
        self.checking.clear();
        self.check_until = None;
        self.bytes = self.items.iter().map(Outgoing::bytes).sum();
    }

    /// Commands carry their own directory, so they can pass unchecked directory reports.
    fn add(&mut self, item: Outgoing) {
        if matches!(item, Outgoing::Command(..)) {
            let ready = self.ready();
            self.bytes += item.bytes();
            self.items.insert(ready, item);
            for (at, ..) in &mut self.checking {
                *at += 1;
            }
            return;
        }
        let merges = Merges::of(&item);
        // A newer title or bell must not cross an unvalidated directory report.
        let after = self.checking.last().map_or(0, |(at, ..)| *at);
        if merges != Merges::No
            && let Some(waiting) = self.items[after..].iter_mut().find(|i| Merges::of(i) == merges)
        {
            self.bytes -= waiting.bytes();
            self.bytes += item.bytes();
            *waiting = item;
            return;
        }
        self.bytes += item.bytes();
        self.items.push(item);
    }

    fn due(&self, now: Instant, content_seq: u64) -> Option<Instant> {
        let effects = self.drained.map_or(now, |at| at + EFFECTS_INTERVAL);
        let due = if self.ready() > 0 {
            Some(effects)
        } else if content_seq != self.told {
            Some(self.told_at.map_or(now, |at| at + OUTPUT_INTERVAL).max(effects))
        } else {
            None
        };
        due.into_iter()
            .chain(self.check_until)
            .min()
            .map(|at| at.max(now))
    }
}

/// Only presses delivered to the program can repeat or receive a release.
struct Down {
    press: InputSeq,
    code: Box<str>,
    release: Bytes,
}

#[derive(Default, Clone, Copy)]
struct PendingInput {
    echo: bool,
    sequence: u64,
    last: LastInput,
    canonical: bool,
}

#[derive(Default, Clone, Copy)]
enum LastInput {
    #[default]
    None,
    Draft,
    Enter,
    Submitted(u32),
}

#[derive(PartialEq, Eq)]
struct PlainPrompt {
    text: String,
    col: u16,
    bracketed: bool,
}

fn plain_prompt(vt: &Backend) -> Option<PlainPrompt> {
    let cursor = vt.cursor();
    if cursor.col == 0 || !crate::manager::draft_ready(vt, false) {
        return None;
    }
    let mut text = String::new();
    vt.read_cells(ned_vt::ScreenPoint { col: 0, ..cursor }, cursor.col, &mut text)
        .ok()?;
    (!text.trim().is_empty()).then(|| PlainPrompt {
        text,
        col: cursor.col,
        bracketed: vt.input_modes().bracketed_paste,
    })
}

pub struct TerminalShared {
    id: TermId,
    writer: OnceLock<JobHandle>,
    /// The PTY can receive queries before the job is attached.
    early: Mutex<Vec<u8>>,
    vt: FairMutex<Backend>,
    /// First cell of ned's exit notice. The grid owns this pin until the terminal is dropped.
    footer: OnceLock<Option<ned_vt::GridRefId>>,
    render: Mutex<Option<RenderState>>,
    modes: SharedModes,
    content_seq: AtomicU64,
    /// Advanced by the parser before a prompt can be inspected or its events delivered.
    command_number: AtomicU64,
    /// The feed that marked this prompt's input (OSC 133 B), zero for a prompt without B.
    input_mark: AtomicU64,
    osc: Mutex<OscStatus>,
    text: Mutex<Weak<TermText>>,
    pulled_back: AtomicU64,
    size: AtomicU64,
    /// Earliest redraw, in nanoseconds after `born`. Zero releases the frame immediately.
    redraw_at: AtomicU64,
    born: Instant,
    visible: AtomicBool,
    exited: AtomicBool,
    /// Independent of event subscriptions, which disappear with the buffer.
    pub(crate) closed: ned_base::CancelToken,
    console_escape: AtomicBool,
    pending_input: Mutex<PendingInput>,
    /// The empty prompt before the first echo, including its cursor column and paste mode.
    prompt: OnceLock<Option<PlainPrompt>>,
    /// Grid references dropped while the engine was busy.
    releases: Mutex<Vec<ned_vt::GridRefId>>,
    resize: ResizeSlot,
    requested: AtomicU64,
    input_refused: AtomicBool,
    /// Held across the nonblocking write so the UI and core agree on which presses got through.
    pressed: Mutex<SmallVec<[Down; 4]>>,
    typed: AtomicU64,
    /// The screen sequence just before the latest edit, plus one. Zero means no user draft.
    user_text: AtomicU64,
    /// An ignored history request does not redraw the input.
    history: AtomicU64,
    outbox: Mutex<Outbox>,
    space: parking_lot::Condvar,
    /// Hold this lock through the entire restore so live output cannot interleave with history.
    first: Mutex<Vec<u8>>,
    has_first: AtomicBool,
    /// The saved tail is the bottom of the viewport until the new console draws text.
    show_saved_tail: AtomicBool,
    /// A copy reader can be on the live screen without following it.
    following: AtomicBool,
    pub(crate) upkeep: Mutex<Upkeep>,
    pub(crate) queue: UpkeepQueue,
    pub(crate) links: Links,
}

/// Order typing across terminals so `api::target` can choose the last one used.
static TYPED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static ENCODER: RefCell<Option<KeyEncoder>> = const { RefCell::new(None) };
}

impl TerminalShared {
    pub(crate) fn new(id: TermId, vt: Backend, links: Links) -> Arc<TerminalShared> {
        let size = vt.size();
        let modes = SharedModes::new(vt.input_modes());
        let born = Instant::now();
        Arc::new(TerminalShared {
            id,
            writer: OnceLock::new(),
            early: Mutex::new(Vec::new()),
            vt: FairMutex::new(vt),
            footer: OnceLock::new(),
            render: Mutex::new(None),
            modes,
            content_seq: AtomicU64::new(0),
            command_number: AtomicU64::new(0),
            input_mark: AtomicU64::new(0),
            osc: Mutex::default(),
            text: Mutex::new(Weak::new()),
            pulled_back: AtomicU64::new(0),
            size: AtomicU64::new(pack(size)),
            redraw_at: AtomicU64::new(0),
            born,
            visible: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            closed: ned_base::CancelToken::detached(),
            console_escape: AtomicBool::new(false),
            pending_input: Mutex::default(),
            prompt: OnceLock::new(),
            releases: Mutex::default(),
            resize: ResizeSlot::default(),
            requested: AtomicU64::new(pack(size)),
            input_refused: AtomicBool::new(false),
            pressed: Mutex::default(),
            typed: AtomicU64::new(0),
            user_text: AtomicU64::new(0),
            history: AtomicU64::new(0),
            outbox: Mutex::new(Outbox::default()),
            space: parking_lot::Condvar::new(),
            first: Mutex::new(Vec::new()),
            has_first: AtomicBool::new(false),
            show_saved_tail: AtomicBool::new(false),
            following: AtomicBool::new(true),
            upkeep: Mutex::new(Upkeep::default()),
            queue: UpkeepQueue::new(born),
            links,
        })
    }

    pub(crate) fn started_at(&self) -> Instant {
        self.born
    }

    pub(crate) fn attach(&self, job: JobHandle) {
        let _already = self.writer.set(job);
        self.reply(&[]);
    }

    /// The `early` lock orders replies across job attachment, ahead of queued input.
    pub(crate) fn reply(&self, replies: &[u8]) {
        let mut early = self.early.lock();
        let Some(job) = self.writer.get() else {
            early.extend_from_slice(replies);
            return;
        };
        if !early.is_empty() {
            job.reply(Bytes::from(std::mem::take(&mut *early)));
        }
        if !replies.is_empty() {
            job.reply(Bytes::copy_from_slice(replies));
        }
    }

    pub fn id(&self) -> TermId {
        self.id
    }

    pub fn job(&self) -> JobId {
        self.writer.get().map(JobHandle::id).unwrap_or_default()
    }

    pub fn job_handle(&self) -> Option<&JobHandle> {
        self.writer.get()
    }

    /// Increases on each PTY feed, after feeding saved history or the exit footer and on an applied resize.
    pub fn content_seq(&self) -> u64 {
        self.content_seq.load(Ordering::Acquire)
    }

    pub(crate) fn command_number(&self) -> u64 {
        self.command_number.load(Ordering::Acquire)
    }

    pub(crate) fn input_mark(&self) -> u64 {
        self.input_mark.load(Ordering::Acquire)
    }

    /// Read inside [`Self::with_backend`] to match the status to the grid.
    pub fn osc_since(&self, since: u64) -> (Option<Arc<str>>, Option<ned_vt::Progress>) {
        let osc = self.osc.lock();
        (
            osc.title
                .as_ref()
                .filter(|(seq, _)| *seq > since)
                .map(|(_, t)| Arc::clone(t)),
            osc.progress.filter(|(seq, _)| *seq > since).map(|(_, p)| p),
        )
    }

    /// On a restored pseudoconsole, clear the grid but feed queries immediately.
    /// The shell may need a reply before it can draw the prompt.
    pub(crate) fn feed_child(
        &self,
        vt: &mut Backend,
        bytes: &[u8],
        effects: &mut Effects,
        fresh_screen: bool,
    ) -> ned_vt::RedrawHint {
        let restoring = fresh_screen || self.show_saved_tail.load(Ordering::Relaxed);
        let following = self.following();
        let at_tail = restoring && following && self.at_tail(&vt.scrollbar());
        // Ghostty pins history itself, but selecting the last screen switches it to
        // the advancing viewport. Keep its first cell through the feed, including pruning.
        let first = (!following && vt.screen() == Screen::Primary)
            .then(|| vt.scrollbar())
            .filter(|bar| bar.offset_from_bottom() == 0)
            .and_then(|bar| {
                vt.track(ned_vt::ScreenPoint {
                    row: crate::text::clamp_row(bar.offset),
                    col: 0,
                })
                .ok()
            });
        if fresh_screen {
            vt.feed(b"\x1b[22J\x1b[H", effects);
        }
        let hint = vt.feed(bytes, effects);
        if let Some(first) = first {
            if vt.screen() == Screen::Primary {
                let row = vt.resolve(first).map_or(0, |p| p.row);
                if vt.scrollbar().offset != u64::from(row) {
                    vt.scroll_viewport(Scroll::Row(row));
                }
            }
            vt.untrack(first);
        }
        if restoring {
            self.show_saved_tail.store(
                vt.screen() == Screen::Primary && !screen_has_text(vt),
                Ordering::Relaxed,
            );
            if at_tail {
                self.scroll_to_tail(vt);
            }
        }
        hint
    }

    pub(crate) fn following(&self) -> bool {
        self.following.load(Ordering::Relaxed)
    }

    /// Update the reader and the feed together while holding the grid lock.
    pub(crate) fn set_following(&self, follow: bool) {
        self.following.store(follow, Ordering::Relaxed);
    }

    /// The history ends in CRLF. This offset leaves its last printed row and the following blank in view
    /// while the rest of the fresh grid is empty.
    pub(crate) fn tail_top(&self, bar: &Scrollbar) -> u64 {
        let top = bar.total.saturating_sub(bar.len);
        if self.show_saved_tail.load(Ordering::Relaxed) {
            top.saturating_sub(bar.len.saturating_sub(1))
        } else {
            top
        }
    }

    fn at_tail(&self, bar: &Scrollbar) -> bool {
        bar.offset >= self.tail_top(bar)
    }

    pub(crate) fn scroll_by(&self, vt: &mut Backend, rows: isize) -> (Scrollbar, bool) {
        vt.scroll_viewport(Scroll::Delta(rows));
        let mut bar = vt.scrollbar();
        let top = self.tail_top(&bar);
        if bar.offset > top {
            vt.scroll_viewport(Scroll::Row(crate::text::clamp_row(top)));
            bar = vt.scrollbar();
        }
        (bar, bar.offset == top)
    }

    pub(crate) fn scroll_to_tail(&self, vt: &mut Backend) -> bool {
        let bar = vt.scrollbar();
        let top = self.tail_top(&bar);
        if self.show_saved_tail.load(Ordering::Relaxed) {
            vt.scroll_viewport(Scroll::Row(crate::text::clamp_row(top)));
        } else {
            vt.scroll_viewport(Scroll::Bottom);
        }
        bar.offset != top
    }

    /// Publish OSC status under the grid lock so readers see a matching pair before events arrive.
    pub(crate) fn finish_feed(&self, effects: &mut Effects, items: &mut Vec<Outgoing>) -> u64 {
        if let Some(mark) = effects.prompts.last() {
            self.command_number.store(mark.command, Ordering::Release);
        }
        let seq = self.changed();
        for mark in effects.prompts.iter().rev().filter(|mark| mark.at.is_some()) {
            let input = match mark.kind {
                PromptKind::CommandStart => seq,
                PromptKind::PromptStart => 0,
                _ => continue,
            };
            self.input_mark.store(input, Ordering::Release);
            break;
        }
        if effects.title.is_some() || effects.progress.is_some() {
            let mut osc = self.osc.lock();
            if let Some(title) = effects.title.take() {
                let title: Arc<str> = Arc::from(title);
                osc.title = Some((seq, Arc::clone(&title)));
                items.push(Outgoing::Event(TermEvent::Title(title)));
            }
            if let Some(progress) = effects.progress.take() {
                osc.progress = Some((seq, progress));
                items.push(Outgoing::Event(TermEvent::Progress(progress)));
            }
        }
        seq
    }

    /// Drop outside the engine lock. The last drop takes it.
    pub(crate) fn text(&self) -> Option<Arc<TermText>> {
        self.text.lock().upgrade()
    }

    pub(crate) fn set_text(&self, text: &Arc<TermText>) {
        *self.text.lock() = Arc::downgrade(text);
    }

    /// A taller grid can pull history back onto the writable screen. Count those rows
    /// even if the grid shrinks again between reads.
    pub fn pulled_back(&self) -> u64 {
        self.pulled_back.load(Ordering::Acquire)
    }

    pub(crate) fn note_pulled_back(&self, rows: u64) {
        if rows > 0 {
            self.pulled_back.fetch_add(rows, Ordering::AcqRel);
        }
    }

    /// The input modes the last feed left, readable without the engine's lock.
    pub fn modes(&self) -> &SharedModes {
        &self.modes
    }

    pub fn size(&self) -> TermSize {
        unpack(self.size.load(Ordering::Acquire))
    }

    pub fn visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    /// When the user last typed into it: larger is later, 0 is never.
    pub fn typed_at(&self) -> u64 {
        self.typed.load(Ordering::Relaxed)
    }

    fn note_typed(&self) {
        self.typed
            .store(TYPED.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    /// The program may have an unfinished line. Its own suggestions and automated pastes don't count.
    pub fn user_text(&self) -> bool {
        let recall = self.history.load(Ordering::Acquire);
        self.user_text.load(Ordering::Acquire) != 0 || recall != 0 && recall <= self.content_seq()
    }

    /// An empty input drawn before a key reached the PTY says nothing about that key.
    pub fn confirm_empty_input(&self, screen: u64) {
        for edit in [&self.user_text, &self.history] {
            let at = edit.load(Ordering::Acquire);
            if at <= screen && self.content_seq() == screen {
                let _ = edit.compare_exchange(at, 0, Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }

    pub fn note_user_text(&self, before: u64) {
        self.user_text.fetch_max(before + 1, Ordering::Release);
    }

    fn note_key(&self, key: &KeyInput, before: u64) {
        let interrupt = key.text_all_mods.as_deref() == Some("\x03")
            || key.mods == Mods::CTRL && matches!(&key.logical, Logical::Char(c) if &**c == "c");
        if interrupt || key.mods.is_empty() && matches!(key.logical, Logical::Named(NamedKey::Enter)) {
            self.user_text.store(0, Ordering::Release);
            self.history.store(0, Ordering::Release);
        } else if self.user_text()
            || key
                .text_all_mods
                .as_deref()
                .or(key.text.as_deref())
                .is_some_and(|s| s.chars().any(|c| !c.is_control()))
        {
            self.note_user_text(before);
        } else if key.mods.is_empty() && matches!(key.logical, Logical::Named(NamedKey::ArrowUp)) {
            self.history.store(before + 1, Ordering::Release);
        }
    }

    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Long holds stall the PTY thread. The text reader takes one page per hold.
    pub fn with_backend<R>(&self, f: impl FnOnce(&mut Backend) -> R) -> R {
        f(&mut self.vt.lock())
    }

    pub(crate) fn engine(&self) -> &FairMutex<Backend> {
        &self.vt
    }

    pub(crate) fn mark_footer(&self, vt: &mut Backend) {
        let at = vt.cursor();
        let _ = self.footer.set(vt.track(at).ok());
    }

    /// Read under the grid lock. If the notice has itself been pruned, no output remains.
    pub(crate) fn footer_row(&self, vt: &Backend) -> Option<u32> {
        self.footer
            .get()
            .map(|pin| pin.and_then(|id| vt.resolve(id)).map_or(0, |at| at.row))
    }

    pub(crate) fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    pub(crate) fn set_exited(&self) {
        self.exited.store(true, Ordering::Release);
        self.pressed.lock().clear();
    }

    pub(crate) fn resize_slot(&self) -> &ResizeSlot {
        &self.resize
    }

    pub(crate) fn request_size(self: &Arc<Self>, size: TermSize) {
        let packed = pack(size);
        if self.requested.swap(packed, Ordering::AcqRel) != packed {
            self.resize.post(size);
            pty_handler::resize_posted(self);
        }
    }

    pub(crate) fn resize_failed(&self, size: TermSize) {
        let _ = self
            .requested
            .compare_exchange(pack(size), 0, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(crate) fn set_size(&self, size: TermSize) {
        self.size.store(pack(size), Ordering::Release);
    }

    pub(crate) fn changed(&self) -> u64 {
        self.content_seq.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Publishes the redraw deadline before the PTY actor unlocks the grid. A UI draw can race the
    /// actor's notification, so extraction checks the same deadline under that lock.
    pub(crate) fn publish_output(&self, modes: VtInputModes, hint: ned_vt::RedrawHint) {
        let old = self.redraw_at.load(Ordering::Relaxed);
        let was_sync = old != 0 && self.modes.load().sync_output;
        let after =
            |delay: Duration| u64::try_from((self.born.elapsed() + delay).as_nanos()).unwrap_or(u64::MAX);
        let deadline = match (modes.sync_output, hint.repaint) {
            (true, _) if !was_sync || hint.sync_begin => after(SYNC_TIMEOUT),
            (true, _) => old,
            (false, Some(true)) if old == 0 || was_sync => after(CLEAR_TIMEOUT),
            (false, Some(true) | None) if !was_sync => old,
            _ => 0,
        };
        if old != deadline {
            self.redraw_at.store(deadline, Ordering::Release);
        }
        self.modes.publish(modes);
    }

    /// Releases the final output and footer because the child cannot finish a synchronized update after exit.
    pub(crate) fn redraw_on_exit(&self) {
        self.redraw_at.store(0, Ordering::Release);
    }

    /// A second tap must follow the first release through the core if that release is still pending.
    pub(crate) fn send_input_key(&self, key: &KeyInput, bypass: bool) -> Result<bool, JobError> {
        self.press(key, bypass, |bytes| self.write_input(bytes))
            .map(|sent| sent.is_some())
    }

    pub(crate) fn tap_if_current(
        self: &Arc<Self>,
        key: &KeyInput,
        seq: u64,
        cancel: ned_base::CancelToken,
    ) -> Result<Option<ned_platform::pty::WriteReceipt>, JobError> {
        let job = self.writer.get().ok_or(JobError::Exited)?;
        let term = Arc::downgrade(self);
        let current = move || {
            term.upgrade()
                .is_some_and(|t| t.with_backend(|_| !t.exited() && t.content_seq() == seq && cancel.commit()))
        };
        self.press(key, false, |bytes| {
            self.accept_input(bytes, |bytes| job.write_if(bytes, Box::new(current)))
        })
    }

    fn press<T>(
        &self,
        key: &KeyInput,
        bypass: bool,
        write: impl FnOnce(Vec<u8>) -> Result<T, JobError>,
    ) -> Result<Option<T>, JobError> {
        if !key.pressed {
            return Ok(None);
        }
        let mut pressed = self.pressed.lock();
        if self.exited() {
            return Err(JobError::Exited);
        }
        if key.repeat {
            if !pressed.iter().any(|down| down.press == key.press) {
                return Ok(None);
            }
        } else if bypass
            && pressed
                .iter()
                .any(|down| down.code == key.code && !down.release.is_empty())
        {
            return Ok(None);
        }

        let modes = self.modes.load();
        let event = vt_key(key);
        let mut bytes = Vec::new();
        if !encode(&modes, &event, &mut bytes) {
            return Ok(None);
        }
        if self.console_escape.load(Ordering::Relaxed) {
            console_escape(&mut bytes);
        }
        let mut release = Vec::new();
        if !key.repeat && modes.kitty.contains(KittyFlags::REPORT_EVENTS) {
            // Use the same key and modifiers even if the user releases a modifier first.
            let up = VtKey {
                action: KeyAction::Release,
                text: None,
                text_all_mods: None,
                ..event
            };
            // A binding or replay sends a tap. Nobody will release it later.
            if key.press == InputSeq::ZERO {
                encode(&modes, &up, &mut bytes);
            } else {
                encode(&modes, &up, &mut release);
            }
        }
        let before = self.content_seq();
        let sent = write(bytes)?;
        self.note_key(key, before);
        if !key.repeat && key.press != InputSeq::ZERO {
            pressed.push(Down {
                press: key.press,
                code: key.code.clone(),
                release: release.into(),
            });
        }
        self.note_typed();
        Ok(Some(sent))
    }

    pub fn holds_key(&self, press: InputSeq) -> bool {
        self.pressed.lock().iter().any(|key| key.press == press)
    }

    /// A release never marks the shell's line or changes the last typed terminal.
    pub(crate) fn send_release(&self, press: InputSeq) -> Result<bool, JobError> {
        let mut pressed = self.pressed.lock();
        let Some(at) = pressed.iter().position(|key| key.press == press) else {
            return Ok(false);
        };
        let bytes = &pressed[at].release;
        if !bytes.is_empty()
            && self.modes.load().kitty.contains(KittyFlags::REPORT_EVENTS)
            && !self.closed.is_cancelled()
            && let Some(job) = self.writer.get()
            && let Err(JobError::Busy) = job.write(bytes.clone())
        {
            return Err(JobError::Busy);
        }
        pressed.swap_remove(at);
        Ok(true)
    }

    /// After its first win32-input-mode event, ConPTY drops a lone ESC or joins it to the next key.
    pub(crate) fn console_keys_sent(&self) {
        self.console_escape.store(true, Ordering::Relaxed);
    }

    /// Input methods commit text directly, bypassing the key encoder.
    pub(crate) fn send_typed_text(&self, text: &str) -> Result<(), JobError> {
        if text.is_empty() {
            return Ok(());
        }
        let bytes = if text.contains(['\n', '\r']) {
            let mut bytes = Vec::new();
            Backend::encode_paste(&self.modes.load(), text, &mut bytes);
            bytes
        } else {
            text.as_bytes().to_vec()
        };
        let before = self.content_seq();
        self.write_input(bytes)?;
        self.note_user_text(before);
        self.note_typed();
        Ok(())
    }

    fn bypass_result(&self, result: Result<bool, JobError>) -> bool {
        match result {
            Ok(sent) => {
                if sent {
                    self.input_refused.store(false, Ordering::Relaxed);
                }
                sent
            }
            Err(err) => {
                if !self.input_refused.swap(true, Ordering::Relaxed) {
                    self.links.core.apply("terminal input", move |cx| {
                        cx.editor().message(format!("Terminal input refused: {err}"))
                    });
                }
                // The bypass handled the key. Routing it again can write it after the warning.
                true
            }
        }
    }

    /// A send can start a remote job without changing which terminal was last typed in.
    pub(crate) fn has_unconfirmed_input(&self) -> bool {
        !matches!(self.pending_input.lock().last, LastInput::None)
    }

    /// Enter alone cannot distinguish the next prompt from a builtin reading an answer.
    pub(crate) fn outstanding_input(&self, vt: &Backend) -> bool {
        let input = *self.pending_input.lock();
        match input.last {
            LastInput::None => false,
            LastInput::Draft | LastInput::Enter => true,
            LastInput::Submitted(row) if vt.cursor().row == row => true,
            LastInput::Submitted(_) => {
                if !input.canonical && self.writer.get().is_some_and(|job| job.line_limit().is_some()) {
                    return true;
                }
                let Some(prompt) = plain_prompt(vt) else {
                    return true;
                };
                match self.prompt.get().and_then(Option::as_ref) {
                    Some(original) => *original != prompt,
                    // Input can reach a starting shell before its first prompt is visible.
                    None => !prompt.bracketed,
                }
            }
        }
    }

    pub(crate) fn write_input(&self, bytes: Vec<u8>) -> Result<(), JobError> {
        let job = self.writer.get().ok_or(JobError::Exited)?;
        self.accept_input(bytes, |bytes| job.write(bytes))
    }

    /// An echo must observe a successful write. A refusal must leave the previous flag alone.
    fn accept_input<T>(
        &self,
        bytes: Vec<u8>,
        write: impl FnOnce(Bytes) -> Result<T, JobError>,
    ) -> Result<T, JobError> {
        let last = match bytes.as_slice() {
            [] => None,
            [3] => Some(LastInput::None),
            [.., b'\r' | b'\n'] => Some(LastInput::Enter),
            _ => Some(LastInput::Draft),
        };
        let mut pending = self.pending_input.lock();
        if matches!(pending.last, LastInput::None) {
            pending.canonical = self.writer.get().is_some_and(|job| job.line_limit().is_some());
        }
        let result = write(bytes.into())?;
        if let Some(last) = last {
            pending.last = last;
        }
        pending.echo = true;
        pending.sequence += 1;
        Ok(result)
    }

    pub(crate) fn activity(&self) -> ned_core::term::TermActivity {
        ned_core::term::TermActivity {
            job: self.job(),
            command: self.command_number(),
            input: self.pending_input.lock().sequence,
        }
    }

    pub(crate) fn take_pending_input(&self, vt: &Backend) -> bool {
        let mut input = self.pending_input.lock();
        if !std::mem::take(&mut input.echo) {
            return false;
        }
        if matches!(input.last, LastInput::Enter) {
            input.last = LastInput::Submitted(vt.cursor().row);
        }
        drop(input);
        self.prompt.get_or_init(|| plain_prompt(vt));
        true
    }

    pub(crate) fn release(self: &Arc<Self>, id: ned_vt::GridRefId) {
        if let Some(mut vt) = self.engine().try_lock() {
            vt.untrack(id);
        } else {
            self.releases.lock().push(id);
            pty_handler::after_reads(self);
        }
    }

    pub(crate) fn release_pending(&self, vt: &mut Backend) {
        for id in self.releases.lock().drain(..) {
            vt.untrack(id);
        }
    }

    /// Only the PTY producer may wait here, with the engine unlocked.
    fn wait_for_space<'a>(
        self: &'a Arc<Self>,
        mut outbox: MutexGuard<'a, Outbox>,
        bytes: usize,
    ) -> MutexGuard<'a, Outbox> {
        if outbox.full(bytes) {
            self.schedule(outbox, Instant::now());
            outbox = self.outbox.lock();
            while !outbox.closed && outbox.full(bytes) {
                self.space.wait(&mut outbox);
            }
        }
        outbox
    }

    /// Exit has its own slot so a supervisor can always finish.
    pub(crate) fn push(self: &Arc<Self>, items: &mut Vec<Outgoing>) {
        let mut outbox = self.outbox.lock();
        for item in items.drain(..) {
            if matches!(item, Outgoing::Event(TermEvent::Exited(_))) {
                outbox.discard_directories();
                self.space.notify_all();
            } else {
                outbox = self.wait_for_space(outbox, item.bytes());
            }
            if outbox.closed {
                return;
            }
            outbox.add(item);
        }
        self.schedule(outbox, Instant::now());
    }

    pub(crate) fn close_outbox(&self) {
        self.closed.cancel();
        let mut outbox = self.outbox.lock();
        outbox.closed = true;
        outbox.discard_directories();
        self.space.notify_all();
    }

    pub(crate) fn check_directories(
        self: &Arc<Self>,
        before: &mut Vec<Outgoing>,
        paths: Vec<PathBuf>,
        content_seq: u64,
    ) {
        if paths.is_empty() {
            return;
        }
        if !before.is_empty() {
            self.push(before);
        }
        let mut outbox = self.outbox.lock();
        for path in paths {
            outbox = self.wait_for_space(outbox, path.as_os_str().len());
            if outbox.closed {
                return;
            }
            outbox.add_directory(path, content_seq);
            // Start the worker here because this batch alone can fill the queue.
            if outbox.checking.len() == 1 && !outbox.checking_worker {
                outbox.checking_worker = true;
                let shared = Arc::clone(self);
                self.links
                    .rt
                    .spawn_blocking(move || shared.validate_directories(is_directory));
            }
        }
        self.schedule(outbox, Instant::now());
    }

    fn validate_directories(self: &Arc<Self>, check: impl Fn(&std::path::Path) -> bool) {
        let mut outbox = self.outbox.lock();
        let mut have_valid = false;
        // Check newest first. A valid path remains at index zero as a fallback
        // while we check any newer reports that arrived during its stat.
        while outbox.checking.len() > usize::from(have_valid) || outbox.late.is_some() {
            let until = outbox.check_until;
            let index = outbox.checking.len().saturating_sub(1);
            let Some((reported, content_seq)) = outbox
                .late
                .clone()
                .or_else(|| outbox.checking.last().map(|(_, path, seq)| (path.clone(), *seq)))
            else {
                break;
            };
            drop(outbox);
            let mapped = ned_platform::proc::share_drive::share_path_blocking(&reported);
            let valid = check(mapped.as_deref().unwrap_or(&reported));
            outbox = self.outbox.lock();
            outbox.release_directories(Instant::now());
            if let Some((latest, seq)) = &outbox.late {
                have_valid = false;
                if *seq != content_seq || latest != &reported {
                    continue;
                }
                outbox.late = None;
                if valid && !outbox.closed && !self.exited() {
                    let dir = mapped.unwrap_or(reported);
                    outbox.add(Outgoing::Event(TermEvent::Cwd { dir, content_seq }));
                }
                break;
            }
            if outbox.check_until != until || outbox.checking.is_empty() {
                have_valid = false;
                continue;
            }
            let path = mapped.unwrap_or(reported);
            if valid {
                outbox.checking.drain(..index);
                outbox.checking[0].1 = path;
                have_valid = true;
            } else {
                outbox.checking.remove(index);
            }
        }
        if let Some((at, dir, content_seq)) = outbox.checking.pop() {
            outbox
                .items
                .insert(at, Outgoing::Event(TermEvent::Cwd { dir, content_seq }));
        }
        outbox.check_until = None;
        outbox.checking_worker = false;
        outbox.bytes = outbox.items.iter().map(Outgoing::bytes).sum();
        self.space.notify_one();
        self.schedule(outbox, Instant::now());
    }

    /// Reschedule after draining so output throttled during the last feed still reaches the core.
    pub(crate) fn reschedule(self: &Arc<Self>) {
        let outbox = self.outbox.lock();
        self.schedule(outbox, Instant::now());
    }

    fn schedule(self: &Arc<Self>, mut outbox: MutexGuard<'_, Outbox>, now: Instant) {
        let Some(due) = outbox.due(now, self.content_seq()) else {
            return;
        };
        if outbox.posted.is_some_and(|posted| posted <= due) {
            return;
        }
        outbox.posted = Some(due);
        drop(outbox);
        let shared = Arc::clone(self);
        let drain = self.links.drain;
        if due <= now {
            self.links.core.apply("terminal", move |cx| drain(cx, &shared));
            return;
        }
        let core = self.links.core.clone();
        self.links.rt.spawn(async move {
            tokio::time::sleep_until(due.into()).await;
            core.apply("terminal", move |cx| {
                if shared.outbox.lock().posted == Some(due) {
                    drain(cx, &shared);
                }
            });
        });
    }

    pub(crate) fn take_events(&self, now: Instant) -> Vec<Outgoing> {
        let mut outbox = self.outbox.lock();
        outbox.posted = None;
        outbox.drained = Some(now);
        outbox.release_directories(now);
        let mut items = std::mem::take(&mut outbox.items);
        if let Some(&(ready, ..)) = outbox.checking.first() {
            let rest = items.split_off(ready);
            for (at, ..) in &mut outbox.checking {
                *at -= ready;
            }
            outbox.items = rest;
            outbox.bytes -= items.iter().map(Outgoing::bytes).sum::<usize>();
        } else {
            outbox.bytes = 0;
        }
        self.space.notify_one();
        let seq = self.content_seq();
        let output_due = outbox.told_at.is_none_or(|at| now >= at + OUTPUT_INTERVAL);
        if seq != outbox.told && output_due {
            outbox.told = seq;
            outbox.told_at = Some(now);
            let output = Outgoing::Event(TermEvent::Output { content_seq: seq });
            let at = match items.last() {
                Some(Outgoing::Event(TermEvent::Exited(_))) => items.len() - 1,
                _ => items.len(),
            };
            items.insert(at, output);
        }
        items
    }

    pub(crate) fn wake_ui(self: &Arc<Self>) {
        if self.visible() {
            let handle: Arc<dyn TermSource> = Arc::clone(self) as Arc<dyn TermSource>;
            self.links.waker.wake(&handle);
        }
    }

    /// The PTY actor feeds history first. A blocking worker covers a quiet program.
    pub fn feed_first(self: &Arc<Self>, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.first.lock().extend_from_slice(&bytes);
        self.has_first.store(true, Ordering::Release);
        let shared = Arc::clone(self);
        drop(self.links.rt.spawn_blocking(move || shared.feed_queued_first()));
    }

    pub(crate) fn feed_queued_first(self: &Arc<Self>) {
        if !self.has_first.load(Ordering::Acquire) {
            return;
        }
        let mut queued = self.first.lock();
        let bytes = std::mem::take(&mut *queued);
        // The saved rows are plain text and never request a terminal reply.
        let mut effects = Effects::default();
        for slice in row_slices(&bytes, FIRST_SLICE) {
            self.vt.lock().feed(slice, &mut effects);
        }
        // Cleared only now: a batch that came meanwhile saw it set and waited for the queue's lock.
        self.has_first.store(false, Ordering::Release);
        drop(queued);
        if bytes.is_empty() {
            return;
        }
        self.changed();
        self.wake_ui();
    }
}

pub(crate) fn screen_has_text(vt: &Backend) -> bool {
    let end = crate::text::clamp_row(vt.scrollbar().total);
    let mut row = end.saturating_sub(u32::from(vt.size().rows));
    let mut text = String::new();
    while row < end {
        text.clear();
        match vt.read_plain_rows(row..end, false, &mut text) {
            Ok(count) if count > 0 && text.trim_matches([' ', '\n']).is_empty() => row += count,
            _ => return true,
        }
    }
    false
}

fn row_slices(bytes: &[u8], max: usize) -> impl Iterator<Item = &[u8]> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let window = &rest[..rest.len().min(max)];
        let end = if window.len() < rest.len() {
            window
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(window.len(), |at| at + 1)
        } else {
            window.len()
        };
        let (slice, tail) = rest.split_at(end);
        rest = tail;
        Some(slice)
    })
}

impl TerminalShared {
    /// A busy engine must leave the previous frame intact for the UI.
    fn update(&self, state: &mut RenderState, now: Instant) -> Result<(), Extracted> {
        let vt = self.vt.try_lock().ok_or(Extracted::Busy)?;
        if self.redraw_deadline().is_some_and(|until| until > now) {
            return Err(Extracted::Same);
        }
        let updated = state.begin_update(&vt);
        drop(vt);
        updated
            .and_then(|()| state.end_update())
            .map_err(|_| Extracted::Same)
    }

    /// Use a separate render state so a screenshot cannot consume changes meant for the windows.
    fn extract_fresh(&self, out: &mut TermRows, now: Instant) -> bool {
        let Ok(mut fresh) = RenderState::new() else {
            return false;
        };
        self.update(&mut fresh, now).is_ok() && fresh.extract(&mut RowsSink { out }, true).unwrap_or(false)
    }

    pub(crate) fn extract_at(&self, out: &mut TermRows, full: bool, now: Instant) -> Extracted {
        let Some(mut render) = self.render.try_lock() else {
            return Extracted::Busy;
        };
        if render.is_none() {
            *render = RenderState::new().ok();
        }
        let Some(state) = render.as_mut() else {
            return Extracted::Same;
        };
        if let Err(kept) = self.update(state, now) {
            return kept;
        }
        match state.extract(&mut RowsSink { out }, full) {
            Ok(true) => Extracted::Rows,
            Ok(false) if full && self.extract_fresh(out, now) => Extracted::Rows,
            _ => Extracted::Same,
        }
    }
}

impl TermSource for TerminalShared {
    fn extract(&self, out: &mut TermRows, full: bool) -> Extracted {
        self.extract_at(out, full, Instant::now())
    }

    fn copy(&self, out: &mut TermRows) -> bool {
        self.extract_fresh(out, Instant::now())
    }

    fn redraw_deadline(&self) -> Option<Instant> {
        match self.redraw_at.load(Ordering::Acquire) {
            0 => None,
            at => Some(self.born + Duration::from_nanos(at)),
        }
    }

    fn send_key(&self, k: &KeyInput) -> bool {
        self.bypass_result(self.send_input_key(k, true))
    }

    fn release_key(&self, press: InputSeq) -> bool {
        self.send_release(press).unwrap_or(false)
    }

    fn send_text(&self, s: &str) {
        self.bypass_result(self.send_typed_text(s).map(|()| true));
    }
}

struct RowsSink<'a> {
    out: &'a mut TermRows,
}

impl FrameSink for RowsSink<'_> {
    fn begin(&mut self, cols: u16, rows: u16, colors: &FrameColors) {
        self.out.resize(cols, rows);
        self.out.default_fg = rgba(colors.foreground);
        self.out.default_bg = rgba(colors.background);
        self.out.cursor.color = colors.cursor.map(rgba);
    }

    fn set_row(&mut self, y: u16, cells: &[VtCell], clusters: &RowClusters<'_>) {
        let row = self.out.row_mut(y);
        for (to, from) in row.iter_mut().zip(cells) {
            *to = TermCell {
                ch: from.ch,
                fg: rgba(from.fg),
                bg: rgba(from.bg),
                flags: CellFlags::from_bits_retain(from.flags.bits()),
            };
        }
        if let Some(line) = self.out.clusters.get_mut(usize::from(y)) {
            update_clusters(line, clusters);
        }
        if let Some(dirty) = self.out.dirty.get_mut(usize::from(y)) {
            *dirty = true;
        }
    }

    fn set_cursor(&mut self, cursor: VtCursor) {
        self.out.cursor = TermCursor {
            col: cursor.col,
            row: cursor.row,
            in_viewport: cursor.in_viewport,
            visible: cursor.visible,
            shape: shape(cursor.shape),
            color: self.out.cursor.color,
        };
    }
}

/// Most clusters survive a redraw, so reuse their allocated strings.
fn update_clusters(line: &mut Vec<(u16, Box<str>)>, clusters: &RowClusters<'_>) {
    if clusters.is_empty() {
        line.clear();
        return;
    }
    let mut kept = 0;
    for (col, text) in clusters.iter() {
        match line.get_mut(kept) {
            Some((at, held)) if *at == col && **held == *text => {}
            Some(slot) => *slot = (col, Box::from(text)),
            None => line.push((col, Box::from(text))),
        }
        kept += 1;
    }
    line.truncate(kept);
}

fn rgba(c: Rgb) -> Rgba {
    Rgba::rgb(c.r, c.g, c.b)
}

fn shape(s: ned_vt::CursorShape) -> CursorShape {
    match s {
        ned_vt::CursorShape::Block => CursorShape::Box,
        ned_vt::CursorShape::Bar => CursorShape::Bar(2),
        ned_vt::CursorShape::Underline => CursorShape::Underline(2),
        ned_vt::CursorShape::HollowBlock => CursorShape::Hollow,
    }
}

/// Win32-input-mode `CSI Vk;Sc;Uc;Kd;Cs;Rc _` for VK_ESCAPE, down then up.
const CONSOLE_ESCAPE: &[u8] = b"\x1b[27;1;27;1;0;1_\x1b[27;1;27;0;0;1_";

/// ConPTY still reads ESC-prefixed sequences normally. Only a lone ESC needs replacing.
fn console_escape(out: &mut Vec<u8>) {
    if out.as_slice() == b"\x1b" {
        out.clear();
        out.extend_from_slice(CONSOLE_ESCAPE);
    }
}

pub(crate) fn encode_key(modes: &VtInputModes, key: &KeyInput, out: &mut Vec<u8>) -> bool {
    encode(modes, &vt_key(key), out)
}

fn encode(modes: &VtInputModes, key: &VtKey<'_>, out: &mut Vec<u8>) -> bool {
    ENCODER.with_borrow_mut(|slot| {
        if slot.is_none() {
            *slot = KeyEncoder::new().ok();
        }
        slot.as_mut()
            .is_some_and(|encoder| encoder.encode(modes, key, out).unwrap_or(false))
    })
}

fn vt_key(key: &KeyInput) -> VtKey<'_> {
    VtKey {
        code: &key.code,
        action: match (key.pressed, key.repeat) {
            (false, _) => KeyAction::Release,
            (true, true) => KeyAction::Repeat,
            (true, false) => KeyAction::Press,
        },
        mods: VtMods::from_bits_truncate(key.mods.bits()),
        text: key.text.as_deref(),
        text_all_mods: key.text_all_mods.as_deref(),
        unshifted: match &key.unmodified {
            Logical::Char(text) => text.chars().next(),
            Logical::Named(NamedKey::Space) => Some(' '),
            _ => None,
        },
        composing: matches!(key.logical, Logical::Dead(_)),
    }
}

fn pack(size: TermSize) -> u64 {
    let px = |v: u32| u64::from(u16::try_from(v).unwrap_or(u16::MAX));
    u64::from(size.cols) | u64::from(size.rows) << 16 | px(size.cell_width) << 32 | px(size.cell_height) << 48
}

fn unpack(packed: u64) -> TermSize {
    let field = |at: u32| (packed >> at) as u16;
    TermSize::new(field(0), field(16), u32::from(field(32)), u32::from(field(48)))
}

#[expect(clippy::disallowed_methods, reason = "local OSC 7 stat on the blocking pool")]
fn is_directory(path: &std::path::Path) -> bool {
    path.is_dir()
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_console_takes_the_escape_key_as_a_key_event() {
        let mut out = b"\x1b".to_vec();
        console_escape(&mut out);
        assert_eq!(out, CONSOLE_ESCAPE);
        for kept in [&b"\x1bx"[..], b"\x1b[D", b"\x1b[3~", b"a"] {
            let mut out = kept.to_vec();
            console_escape(&mut out);
            assert_eq!(out, kept);
        }
    }

    pub(crate) fn terminal(rt: tokio::runtime::Handle, waker: TermWaker) -> Arc<TerminalShared> {
        let (core, _lane) = ned_core::runtime::service_lane();
        let backend = Backend::new(&ned_vt::TermConfig::default()).unwrap();
        TerminalShared::new(
            TermId::default(),
            backend,
            Links {
                core,
                rt,
                waker,
                drain: |_, _| {},
            },
        )
    }

    #[cfg(feature = "ghostty")]
    pub(crate) fn hold_directory(term: &TerminalShared) {
        term.outbox.lock().add_directory(PathBuf::from("."), 1);
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn output_waits_observe_command_boundaries_and_new_rows_between_steps() {
        use crate::api::{OutputScan, Scope};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let shared = terminal(rt.handle().clone(), TermWaker::inert());
        let feed = |bytes: &[u8]| shared.with_backend(|vt| vt.feed(bytes, &mut Effects::default()));
        let scan = |pattern, source| {
            OutputScan::new(Arc::clone(&shared), regex::Regex::new(pattern).unwrap(), source)
        };
        feed(b"earlier\r\n");
        assert!(!scan("earlier", Scope::LastOutput).step());
        feed(b"\x1b]133;A\x07$ \x1b]133;B\x07echo latest\r\n\x1b]133;C\x07latest\r\n\x1b]133;D;0\x07");
        assert!(scan("^latest$", Scope::LastOutput).step());
        assert!(!scan("earlier", Scope::LastOutput).step());
        let tail = Scope::Recent {
            lines: 1,
            unwrapped: true,
        };
        assert!(scan("^$", tail).step(), "the last row is blank");
        let mut burst = scan("fresh", tail);
        assert!(!burst.step());
        feed(b"fresh\r\na\r\nb\r\n");
        assert!(burst.step(), "new output above the last blank row");
        let mut excluded = scan("earlier", tail);
        assert!(!excluded.step());
        feed(b"unrelated\r\n");
        assert!(!excluded.step(), "a wake must not admit an excluded row");
        feed(b"\x1b[H");
        let mut above = scan("unrelated", tail);
        assert!(!above.step());
        feed(b"redraw");
        assert!(!above.step(), "moving the cursor above old text cannot admit it");
        feed(&b"scroll\r\n".repeat(50));
        assert!(!excluded.step(), "scrolling must not admit an excluded row");
        let mut wait = scan("needle", tail);
        assert!(!wait.step());
        feed(b"needle\r\na\r\nb\r\n");
        assert!(wait.step(), "a burst between checks exceeded the initial limit");
        let mut engine = shared.engine().lock();
        drop(wait);
        assert_eq!(shared.releases.lock().len(), 1);
        shared.release_pending(&mut engine);
        assert!(shared.releases.lock().is_empty());
    }

    #[test]
    fn history_recall_can_fill_an_empty_input() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let term = terminal(rt.handle().clone(), TermWaker::inert());
        let before = term.content_seq();
        term.note_key(&KeyInput::spec("RET")[0], before);
        term.note_key(&KeyInput::spec("<up>")[0], before);
        term.confirm_empty_input(before);
        assert!(!term.user_text(), "an ignored Up left the input alone");
        let recalled = term.changed();
        assert!(term.user_text(), "a recall redrew the input");
        term.note_key(&KeyInput::spec("<down>")[0], recalled);
        term.confirm_empty_input(recalled);
        assert!(term.user_text(), "the screen predates Down");
        term.confirm_empty_input(term.changed());
        assert!(!term.user_text(), "the program redrew an empty input");
    }

    #[test]
    fn an_old_empty_screen_cannot_clear_newer_typing() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let term = terminal(rt.handle().clone(), TermWaker::inert());
        let before = term.content_seq();
        term.note_user_text(before);
        term.confirm_empty_input(before);
        assert!(term.user_text());
        let erased = term.changed();
        term.note_user_text(erased);
        term.confirm_empty_input(erased);
        assert!(term.user_text());
        let after = term.changed();
        term.confirm_empty_input(after);
        assert!(!term.user_text());
    }

    #[test]
    fn refused_input_does_not_mark_a_shell_line_or_clear_an_earlier_write() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let term = terminal(rt.handle().clone(), TermWaker::inert());
        let pending = || term.with_backend(|vt| term.take_pending_input(vt));
        let refuse = || term.accept_input::<()>(vec![3], |_| Err(JobError::Busy));
        assert!(refuse().is_err());
        assert!(!pending());
        assert_eq!(term.activity().input, 0);
        term.accept_input(vec![b'a'], |_| {
            assert!(term.pending_input.try_lock().is_none());
            Ok(())
        })
        .unwrap();
        assert!(refuse().is_err());
        assert!(pending());
        assert!(!pending());
        assert!(term.with_backend(|vt| term.outstanding_input(vt)));
        assert_eq!(term.activity().input, 1);
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_restored_conpty_keeps_the_saved_rows_until_the_prompt() {
        for scroll in [false, true] {
            restored_conpty(scroll);
        }
    }

    #[cfg(feature = "ghostty")]
    fn restored_conpty(scroll: bool) {
        use crate::api::{Scope, read_rows};
        use ned_core::term::CopyMotion;
        use ned_proc::{OutputBatch, OutputSink, OutputStream};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let (wake, frame) = std::sync::mpsc::channel();
        let shared = terminal(
            rt.handle().clone(),
            TermWaker(Arc::new(move |_| wake.send(()).unwrap())),
        );
        shared.set_visible(true);
        let lines: Vec<_> = (1..=100).map(|n| format!("saved {n}")).collect();
        shared.feed_first(format!("{}\r\n", lines.join("\r\n")).into_bytes());
        #[expect(
            clippy::disallowed_methods,
            reason = "the test thread waits for the real background feed's first UI wake"
        )]
        frame
            .recv_timeout(Duration::from_secs(5))
            .expect("restored rows woke the UI before any child output");
        let visible = || {
            let mut rows = TermRows::default();
            let now = shared.redraw_deadline().unwrap_or_else(Instant::now);
            assert_eq!(shared.extract_at(&mut rows, true, now), Extracted::Rows);
            (0..rows.rows).map(|y| rows.row_text(y)).collect::<Vec<_>>()
        };
        let saved = visible();
        assert!(saved.iter().any(|line| line == "saved 100"));
        let mut sink = pty_handler::PtySink::new(Arc::clone(&shared), std::path::Path::new("."), true, false);
        let mut batch = |bytes: &'static [u8]| {
            sink.batch(OutputBatch {
                stream: OutputStream::Pty,
                bytes: Bytes::from_static(bytes),
            })
        };
        batch(b"\x1b[?9001h\x1b[?1004h\x1b[?25l\x1b[2");
        assert_eq!(visible(), saved);
        batch(b"J\x1b[m\x1b[H");
        assert_eq!(visible(), saved, "the child is quiet after clear and home");
        let quiet = if scroll {
            let mut selected = String::new();
            shared.with_backend(|vt| {
                let row = crate::text::clamp_row(vt.scrollbar().offset);
                vt.read_cells(ned_vt::ScreenPoint { row, col: 0 }, 8, &mut selected)
                    .unwrap();
                shared.scroll_to_tail(vt);
                let bar = vt.scrollbar();
                let tail = shared.tail_top(&bar);
                let last = crate::text::clamp_row(tail + bar.len - 1);
                assert!(
                    u64::from(last) + 1 < bar.total,
                    "the quiet console has hidden rows"
                );
                let mut model = crate::copy_model::Model::default();
                let start = crate::carry::Named::at(ned_vt::ScreenPoint { row, col: 0 });
                model.select(vt, start, None);
                let down = CopyMotion::Page {
                    rows: i64::from(vt.size().rows) - 2,
                    counted: false,
                };
                assert!(model.motion(vt, &bar, tail, down).1);
                assert_eq!(model.head(vt).unwrap().row, last);
                assert!(!model.motion(vt, &bar, tail, down).1, "already at the saved end");
                model.select(vt, start, None);
                model.motion(vt, &bar, tail, CopyMotion::Boundary { end: true });
                assert_eq!(
                    model.head(vt).unwrap().row,
                    last,
                    "no point in the hidden blank rows"
                );
                model.untrack(vt);
            });
            assert_eq!(
                selected, saved[0],
                "selecting the first row gets the displayed text"
            );
            assert_eq!(visible(), saved, "leaving copy mode keeps the saved rows");
            shared.with_backend(|vt| shared.scroll_by(vt, -3));
            let scrolled = visible();
            assert_eq!(&scrolled[3..], &saved[..saved.len() - 3], "one wheel notch");
            assert!(shared.with_backend(|vt| shared.scroll_by(vt, 6).1));
            assert_eq!(visible(), saved, "scrolling down stops at the saved tail");
            shared.with_backend(|vt| shared.scroll_by(vt, -3));
            scrolled
        } else {
            saved
        };
        batch(b"\x1b]0;PowerShell\x07\x1b[?25h");
        assert_eq!(visible(), quiet, "the title and cursor mode drew no text");
        batch(b"fresh");
        if scroll {
            assert_eq!(visible(), quiet, "the prompt preserves manual scrolling");
            shared.with_backend(|vt| shared.scroll_to_tail(vt));
        }
        assert_eq!(visible()[0], "fresh");
        batch(b"$ ");
        assert_eq!(
            read_rows(&shared, Scope::Visible, None, &ned_base::CancelToken::never()).unwrap(),
            "fresh$"
        );
        assert_eq!(
            read_rows(&shared, Scope::All, None, &ned_base::CancelToken::never()).unwrap(),
            format!("{}\nfresh$", lines.join("\n"))
        );
        batch(b"\x1b[2J\x1b[Hnext");
        assert_eq!(
            read_rows(&shared, Scope::All, None, &ned_base::CancelToken::never()).unwrap(),
            format!("{}\nnext", lines.join("\n"))
        );
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn output_that_reports_a_directory_of_another_machine_starts_no_lookup() {
        use ned_proc::{OutputBatch, OutputSink, OutputStream};

        // The one blocking thread is busy, so a lookup stays queued where the test can see it.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (_release, held) = std::sync::mpsc::channel::<()>();
        #[expect(
            clippy::disallowed_methods,
            reason = "the wait keeps the test's own thread busy"
        )]
        let _busy = rt.spawn_blocking(move || held.recv());
        let lookups = |start: &str, reports: &str| {
            let shared = terminal(rt.handle().clone(), TermWaker::inert());
            let mut sink =
                pty_handler::PtySink::new(Arc::clone(&shared), std::path::Path::new(start), false, false);
            sink.batch(OutputBatch {
                stream: OutputStream::Pty,
                bytes: Bytes::copy_from_slice(reports.as_bytes()),
            });
            let outbox = shared.outbox.lock();
            let moved = |item: &Outgoing| matches!(item, Outgoing::Event(TermEvent::Cwd { .. }));
            outbox.checking.len() + outbox.items.iter().filter(|item| moved(item)).count()
        };
        let mut foreign = "\x1b]7;file:///ssh:evil.example:/x\x07".to_owned();
        if ned_platform::RUNNING_ON_WINDOWS {
            foreign.push_str(concat!(
                "\x1b]7;file:////evil.example/share\x07",
                "\x1b]7;kitty-shell-cwd:///\\\\evil.example\\share\x1b\\",
                "\x1b]9;9;\\\\evil.example\\share\x07",
                "\x1b]1337;CurrentDir=//evil.example/share\x07",
            ));
        }
        for start in ["/work", "/ssh:box:/work"] {
            assert_eq!(lookups(start, &foreign), 0, "{start}");
            assert_eq!(lookups(start, "\x1b]7;file:///srv\x07"), 1, "{start}");
        }
    }

    #[cfg(feature = "ghostty")]
    #[test]
    fn a_restored_ssh_terminal_leaves_application_clears_intact() {
        use crate::api::{Scope, read_rows};
        use ned_platform::remote::process::{Fed, Preamble};
        use ned_proc::{OutputBatch, OutputSink, OutputStream};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let shared = terminal(rt.handle().clone(), TermWaker::inert());
        shared.feed_first(b"saved row\r\n".to_vec());
        let mut sink = pty_handler::PtySink::new(
            Arc::clone(&shared),
            std::path::Path::new("/ssh:pc:/home"),
            true,
            false,
        );
        let mut preamble = Preamble::new();
        let mut remote = |bytes: &'static [u8]| {
            if let Fed::Output { rest, .. } = preamble.feed(Bytes::from_static(bytes)) {
                sink.batch(OutputBatch {
                    stream: OutputStream::Pty,
                    bytes: rest,
                });
            }
        };
        remote(b"\x1b[2J\x1b[HWelcome\r\n");
        remote(b"\x1ened\x1e77\r\nremote$ ");
        remote(b"command\r\nlive output");
        assert_eq!(
            read_rows(&shared, Scope::All, None, &ned_base::CancelToken::never()).unwrap(),
            "saved row\nremote$ command\nlive output"
        );
        remote(b"\x1b[2J\x1b[Hnext screen");
        assert_eq!(
            read_rows(&shared, Scope::All, None, &ned_base::CancelToken::never()).unwrap(),
            "saved row\nnext screen"
        );
    }

    #[test]
    fn a_slow_directory_arrives_after_queued_output_unless_the_terminal_exited() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for exit in [false, true] {
            let term = terminal(rt.handle().clone(), TermWaker::inert());
            term.outbox.lock().add_directory(PathBuf::from("."), 1);
            term.validate_directories(|_| {
                term.changed();
                term.push(&mut vec![Outgoing::Event(TermEvent::Bell)]);
                let now = Instant::now();
                assert_eq!(term.outbox.lock().due(now, 1), Some(now));
                assert!(matches!(
                    &term.take_events(now)[..],
                    [Outgoing::Event(TermEvent::Output { .. })]
                ));
                let deadline = term.outbox.lock().check_until.expect("pending directory");
                if exit {
                    term.set_exited();
                    term.push(&mut vec![Outgoing::Event(TermEvent::Exited(
                        ExitInfo::NOT_STARTED,
                    ))]);
                    assert!(matches!(
                        &term.take_events(now)[..],
                        [
                            Outgoing::Event(TermEvent::Bell),
                            Outgoing::Event(TermEvent::Exited(_))
                        ]
                    ));
                } else {
                    assert_eq!(term.outbox.lock().due(now, 1), Some(deadline));
                    assert!(matches!(
                        &term.take_events(deadline)[..],
                        [Outgoing::Event(TermEvent::Bell)]
                    ));
                }
                true
            });
            let late = term.take_events(Instant::now());
            if exit {
                assert!(late.is_empty());
            } else {
                assert!(matches!(
                    &late[..],
                    [Outgoing::Event(TermEvent::Cwd { content_seq: 1, .. })]
                ));
            }
            assert_eq!(term.outbox.lock().bytes, 0);
        }
    }

    #[test]
    fn directory_checks_keep_later_events_in_order_and_skip_superseded_reports() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let term = terminal(rt.handle().clone(), TermWaker::inert());
        let now = Instant::now();
        {
            let mut queue = term.outbox.lock();
            queue.add(Outgoing::Event(TermEvent::Bell));
            queue.add_directory(PathBuf::from("."), 1);
            queue.add(Outgoing::Event(TermEvent::Bell));
            queue.add(Outgoing::Clipboard(Arc::from("after")));
        }
        let command = ned_vt::ShellCommand {
            line: Some(Arc::from("make")),
            cwd: None,
            started: None,
            finished: None,
        };
        term.outbox.lock().add(Outgoing::Command(1, command));
        assert!(
            matches!(
                &term.take_events(now)[..],
                [Outgoing::Event(TermEvent::Bell), Outgoing::Command(1, _)]
            ),
            "a command does not wait for a directory"
        );
        let deadline = term.outbox.lock().check_until;
        assert_eq!(term.outbox.lock().due(now, 0), deadline);
        let latest = PathBuf::from("..");
        term.check_directories(&mut Vec::new(), vec![latest.clone()], 2);
        term.validate_directories(is_directory);
        let items = term.take_events(now);
        assert!(
            matches!(&items[..], [Outgoing::Event(TermEvent::Bell), Outgoing::Clipboard(_), Outgoing::Event(TermEvent::Cwd { dir, content_seq: 2 })] if dir == &latest)
        );
    }

    #[test]
    fn effect_backpressure_limits_both_event_count_and_payload() {
        let mut queue = Outbox::default();
        let small = Outgoing::Clipboard(Arc::from("x"));
        for _ in 0..MAX_EFFECTS {
            assert!(!queue.full(small.bytes()));
            queue.add(small.clone());
        }
        assert!(queue.full(small.bytes()));
        let mut queue = Outbox::default();
        let big = Outgoing::Clipboard(Arc::from("a".repeat(MAX_EFFECT_BYTES)));
        assert!(!queue.full(big.bytes()));
        queue.add(big);
        assert!(queue.full(small.bytes()));
        let mut queue = Outbox::default();
        for _ in 0..MAX_EFFECTS {
            queue.add_directory(PathBuf::from("."), 1);
        }
        assert!(queue.full(1));
        assert_eq!(queue.bytes, MAX_EFFECTS);
    }
}
