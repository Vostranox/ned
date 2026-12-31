// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Taking snapshots paces background builds. Holding them simulates a window busy presenting.

use std::cell::{RefCell, RefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ned_base::{FrameId, InputSeq, ViewId};
use ned_display::{
    InputEvent, InputOrigin, KeyInput, KeyboardOpts, Mods, PointerKind, Snapshot, TextSource, UiMsg,
    chord_of, hit_test,
};
use ned_render::TermCopies;
use parking_lot::Mutex;

use crate::assemble::UiParts;
use crate::headless::screen;

#[derive(Debug)]
pub struct FakeUi {
    parts: UiParts,
    wakes: Arc<AtomicU64>,
    shown: Arc<Snapshot>,
    /// Start tracking grids on the first screen read, then keep them current between recordings.
    terminals: RefCell<Option<TermCopies>>,
    for_tasks: Arc<Mutex<Arc<Snapshot>>>,
    next_seq: u64,
    sent: u64,
    holding: bool,
    /// The last pointer position in frame pixels, hit-tested afresh on a wheel turn.
    pointer: Option<(FrameId, (f32, f32))>,
    cursor_lines: Option<Vec<String>>,
    screens: Option<Vec<(Instant, String)>>,
    snapshots: Option<Vec<Arc<Snapshot>>>,
}

impl FakeUi {
    pub fn new(parts: UiParts, wakes: Arc<AtomicU64>) -> Self {
        Self {
            parts,
            wakes,
            shown: Arc::new(Snapshot::default()),
            terminals: RefCell::default(),
            for_tasks: Arc::default(),
            next_seq: 1,
            sent: 0,
            holding: false,
            pointer: None,
            cursor_lines: None,
            screens: None,
            snapshots: None,
        }
    }

    pub fn take_pending(&mut self, clock: &dyn ned_base::Clock) -> bool {
        if self.holding || !self.parts.snapshots.pending() {
            return false;
        }
        self.shown = self.parts.snapshots.take();
        for pending in &self.shown.on_present {
            pending.shown(clock.now());
        }
        *self.for_tasks.lock() = Arc::clone(&self.shown);
        if let Some((_, id)) = self.shown.unseen_question {
            self.send(UiMsg::QuestionShown(id));
        }
        if let Some(lines) = &mut self.cursor_lines {
            lines.push(screen::cursor_line(&self.shown));
        }
        if let Some(terms) = self.terminals.get_mut() {
            terms.refresh(&self.shown.frames, Instant::now());
            if let Some(screens) = &mut self.screens {
                let screen = screen::text(&self.shown, terms);
                screens.push((Instant::now(), screen));
            }
        }
        if let Some(snapshots) = &mut self.snapshots {
            snapshots.push(Arc::clone(&self.shown));
        }
        true
    }

    pub fn record_cursor(&mut self) {
        self.cursor_lines = Some(vec![screen::cursor_line(&self.shown)]);
    }

    pub fn take_cursor_lines(&mut self) -> Vec<String> {
        self.cursor_lines.take().unwrap_or_default()
    }

    /// PTY output can change without the core publishing a new snapshot.
    pub(super) fn terminal_rows(&self) -> RefMut<'_, TermCopies> {
        let mut terms = RefMut::map(self.terminals.borrow_mut(), Option::get_or_insert_default);
        terms.refresh(&self.shown.frames, Instant::now());
        terms
    }

    pub fn screen(&self) -> String {
        screen::text(&self.shown, &self.terminal_rows())
    }

    pub fn record_screens(&mut self) {
        self.screens = Some(vec![(Instant::now(), self.screen())]);
    }

    pub fn take_screens(&mut self) -> Vec<String> {
        self.screens
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    pub(super) fn first_frame(&self, since: Instant, text: &str) -> Option<Instant> {
        self.screens
            .as_ref()?
            .iter()
            .find(|(at, screen)| *at >= since && screen.contains(text))
            .map(|(at, _)| *at)
    }

    pub fn record_snapshots(&mut self) {
        self.snapshots = Some(vec![Arc::clone(&self.shown)]);
    }

    pub fn take_snapshots(&mut self) -> Vec<Arc<Snapshot>> {
        self.snapshots.take().unwrap_or_default()
    }

    pub fn shown(&self) -> &Arc<Snapshot> {
        &self.shown
    }

    pub fn shown_to_tasks(&self) -> Arc<Mutex<Arc<Snapshot>>> {
        Arc::clone(&self.for_tasks)
    }

    pub fn hold(&mut self, holding: bool) {
        self.holding = holding;
    }

    pub fn wakes(&self) -> u64 {
        self.wakes.load(Ordering::SeqCst)
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Like a window, fire the interrupt before queuing the key so a busy core can see it.
    pub fn key(&mut self, key: KeyInput, origin: InputOrigin) {
        let Some(chord) = chord_of(&key, &KeyboardOpts::default()) else {
            return;
        };
        let interrupt = chord
            .interrupts(&self.parts.snapshots.interrupt_keys())
            .then(|| self.parts.interrupt.on_quit_key())
            .flatten();
        let seq = self.seq();
        self.send(UiMsg::Input(InputEvent::Key {
            seq,
            key,
            chord,
            interrupt,
            bypassed: false,
            origin,
        }));
    }

    pub fn text(&mut self, text: &str, source: TextSource) {
        let seq = self.seq();
        self.send(UiMsg::Input(InputEvent::Text {
            seq,
            text: Box::from(text),
            source,
        }));
    }

    /// `cols` and `rows` count wheel notches when discrete, otherwise cells of touchpad travel.
    pub fn wheel(&mut self, frame: FrameId, view: ViewId, (cols, rows): (f32, f32), discrete: bool) {
        let seq = self.seq();
        let hit = self.pointer.and_then(|(id, (x, y))| {
            let shown = self.shown.frames.iter().find(|f| f.id == frame && id == frame)?;
            hit_test(shown, x, y).filter(|hit| hit.view == Some(view))
        });
        self.send(UiMsg::Input(InputEvent::Wheel {
            seq,
            frame,
            view: Some(view),
            target: hit.map(|hit| hit.target).unwrap_or_default(),
            buffer: hit.and_then(|hit| hit.buffer),
            rows,
            cols,
            discrete,
            mods: Mods::empty(),
        }));
    }

    pub fn send(&mut self, msg: UiMsg) {
        if let UiMsg::Input(InputEvent::Pointer { frame, pos, kind, .. }) = &msg {
            self.pointer = (*kind != PointerKind::Leave).then_some((*frame, *pos));
        }
        self.sent += 1;
        self.parts.input.send(msg);
    }

    pub fn parts(&self) -> &UiParts {
        &self.parts
    }

    fn seq(&mut self) -> InputSeq {
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        seq
    }
}
