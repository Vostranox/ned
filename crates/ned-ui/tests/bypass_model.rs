// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Model layer 950 with independent bindings. Bump the epoch before changing routes
//! as `Editor::routing_changed` does. Replayed input goes ahead of queued events.

#![allow(clippy::unwrap_used, reason = "a test stops at its first broken expectation")]

use ned_display::StyleId;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ned_base::{BufferId, FrameId, InputSeq, Version, ViewId, WireId};
use ned_display::{
    ChordSet, EchoSnap, FrameSnap, ImeRequest, InputEvent, InputOrigin, Key, KeyInput, KeyOrText,
    KeyboardOpts, RectPx, Rgba, RouteEpoch, RouteMode, Snapshot, TermHandle, TermRoute, TermRows, TermSource,
    TextView, ViewContent, ViewGeom, ViewSnap, chord_of,
};
use ned_ui::bypass::Bypass;

/// The keys the streams are made of, printable ones more often.
const KEYS: &[&str] = &[
    "a", "b", "c", "o", "q", "x", "a", "b", "RET", "C-s", "C-a", "C-e", "M-a", "M-m", "<f12>", "<f3>",
    "<f4>", "<f5>",
];

const RESERVED: &[&str] = &[
    "C-s", "C-d", "C-u", "C-a", "C-e", "M-a", "M-e", "M-m", "<f12>", "<f3>", "<f4>", "<f5>",
];

/// A deterministic random source (xorshift64*).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % n
    }
}

#[derive(Default)]
struct Pty {
    bytes: Mutex<Vec<u8>>,
}

impl Pty {
    fn bytes(&self) -> Vec<u8> {
        self.bytes.lock().unwrap().clone()
    }
}

fn encode(k: &KeyInput) -> Option<Vec<u8>> {
    let chord = chord_of(k, &KeyboardOpts::default())?;
    Some(match chord {
        KeyOrText::Text(text) => text.as_bytes().to_vec(),
        KeyOrText::Chord(key) => format!("[{key}]").into_bytes(),
    })
}

impl TermSource for Pty {
    fn extract(&self, _out: &mut TermRows, _full: bool) -> ned_display::Extracted {
        ned_display::Extracted::Same
    }

    fn send_key(&self, k: &KeyInput) -> bool {
        match encode(k) {
            Some(bytes) => {
                self.bytes.lock().unwrap().extend(bytes);
                true
            }
            None => false,
        }
    }

    fn send_text(&self, s: &str) {
        self.bytes.lock().unwrap().extend(s.as_bytes());
    }
}

fn wire(n: u32) -> u64 {
    (1 << 32) | u64::from(n)
}

fn view_id(n: u32) -> ViewId {
    ViewId::from_wire(wire(n)).unwrap()
}

fn term_view() -> ViewId {
    view_id(1)
}

fn text_view() -> ViewId {
    view_id(2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Char,
    Passthrough,
    Copy,
}

fn name(chord: &KeyOrText) -> String {
    match chord {
        KeyOrText::Chord(key) => key.to_string(),
        KeyOrText::Text(text) => text.to_string(),
    }
}

struct Core {
    pty: Arc<Pty>,
    epoch: RouteEpoch,
    reserved: Arc<ChordSet>,
    passthrough_reserved: Arc<ChordSet>,
    focus_term: bool,
    mode: Mode,
    prefix: bool,
    recording: Option<Vec<KeyInput>>,
    last_macro: Vec<KeyInput>,
    replay: VecDeque<KeyInput>,
    replaying: bool,
    text: String,
    lane: VecDeque<InputEvent>,
    input_seq: InputSeq,
    published: Option<Arc<Snapshot>>,
    publishes: u64,
}

fn chords(names: &[&str]) -> Arc<ChordSet> {
    let keys = names.iter().filter_map(|n| {
        let input = KeyInput::spec(n).remove(0);
        chord_of(&input, &KeyboardOpts::default()).and_then(|c| c.key())
    });
    Arc::new(ChordSet::new(keys))
}

impl Core {
    fn new(pty: Arc<Pty>) -> Core {
        Core {
            pty,
            epoch: RouteEpoch::new(),
            reserved: chords(RESERVED),
            passthrough_reserved: chords(&["<f12>"]),
            focus_term: true,
            mode: Mode::Char,
            prefix: false,
            recording: None,
            last_macro: Vec::new(),
            replay: VecDeque::new(),
            replaying: false,
            text: String::new(),
            lane: VecDeque::new(),
            input_seq: InputSeq::ZERO,
            published: None,
            publishes: 0,
        }
    }

    fn change(&mut self, f: impl FnOnce(&mut Core)) {
        self.epoch.bump();
        f(self);
    }

    fn routes_to_pty(&self, chord: &KeyOrText) -> bool {
        let key = chord.key();
        let reserved = match self.mode {
            Mode::Char => &self.reserved,
            Mode::Passthrough => &self.passthrough_reserved,
            Mode::Copy => return false,
        };
        self.focus_term
            && !self.prefix
            && self.recording.is_none()
            && !self.replaying
            && self
                .lane
                .iter()
                .all(|e| matches!(e, InputEvent::Key { bypassed: true, .. }))
            && key.is_none_or(|k| !reserved.contains(&k))
    }

    fn route(&mut self, key: KeyInput, chord: &KeyOrText, origin: InputOrigin) {
        let name = name(chord);
        let macro_key = matches!(name.as_str(), "<f3>" | "<f4>" | "<f5>");
        if origin == InputOrigin::Interactive
            && !macro_key
            && let Some(recording) = &mut self.recording
        {
            recording.push(key.clone());
        }
        if self.prefix {
            self.change(|core| {
                core.prefix = false;
                if name == "o" {
                    core.focus_term = !core.focus_term;
                }
            });
            return;
        }
        if !self.focus_term {
            match name.as_str() {
                "M-m" => self.change(|core| core.prefix = true),
                _ if macro_key => self.macro_command(&name),
                _ => self.text.push_str(&name),
            }
            return;
        }
        match self.mode {
            Mode::Char if self.reserved.contains(&chord.key().unwrap_or(Key::char('\0'))) => {
                self.command(&name)
            }
            Mode::Passthrough if name == "<f12>" => self.change(|core| core.mode = Mode::Char),
            Mode::Copy if name == "q" => self.change(|core| core.mode = Mode::Char),
            Mode::Copy => {}
            Mode::Char | Mode::Passthrough => {
                self.pty.send_key(&key);
            }
        }
    }

    fn command(&mut self, name: &str) {
        match name {
            "M-m" => self.change(|core| core.prefix = true),
            "<f12>" => self.change(|core| core.mode = Mode::Passthrough),
            "C-s" => self.change(|core| core.mode = Mode::Copy),
            "<f3>" | "<f4>" | "<f5>" => self.macro_command(name),
            _ => {}
        }
    }

    fn macro_command(&mut self, name: &str) {
        match name {
            "<f3>" if self.recording.is_none() => self.change(|core| core.recording = Some(Vec::new())),
            "<f4>" if self.recording.is_some() => self.change(|core| {
                core.last_macro = core.recording.take().unwrap_or_default();
            }),
            "<f5>" if self.recording.is_none() && !self.replaying && !self.last_macro.is_empty() => {
                self.change(|core| {
                    core.replay = core.last_macro.iter().cloned().collect();
                    core.replaying = true;
                });
            }
            _ => {}
        }
    }

    fn input(&mut self, event: InputEvent) {
        let InputEvent::Key {
            seq,
            key,
            chord,
            bypassed,
            ..
        } = event
        else {
            return;
        };
        if bypassed {
            // Bookkeeping only: the key reached the PTY already.
            if let Some(recording) = &mut self.recording {
                recording.push(key);
            }
        } else {
            self.route(key, &chord, InputOrigin::Interactive);
        }
        self.input_seq = seq;
    }

    fn batch(&mut self, n: usize) {
        for _ in 0..n {
            if let Some(key) = self.replay.pop_front() {
                let chord = chord_of(&key, &KeyboardOpts::default()).unwrap();
                self.route(key, &chord, InputOrigin::Replay);
                if self.replay.is_empty() {
                    self.change(|core| core.replaying = false);
                }
            } else if let Some(event) = self.lane.pop_front() {
                self.input(event);
            } else {
                break;
            }
        }
        self.publish();
    }

    fn timer(&mut self) {
        self.change(|core| core.focus_term = !core.focus_term);
        self.publish();
    }

    fn idle(&self) -> bool {
        self.lane.is_empty() && self.replay.is_empty()
    }

    fn publish(&mut self) {
        let route = (self.focus_term && self.mode != Mode::Copy).then(|| {
            Arc::new(TermRoute {
                epoch: self.epoch.load(),
                view: term_view(),
                term: Arc::clone(&self.pty) as TermHandle,
                mode: match self.mode {
                    Mode::Passthrough => RouteMode::Passthrough,
                    Mode::Char | Mode::Copy => RouteMode::Char,
                },
                reserved: match self.mode {
                    Mode::Passthrough => Arc::clone(&self.passthrough_reserved),
                    Mode::Char | Mode::Copy => Arc::clone(&self.reserved),
                },
                prefix_pending: self.prefix,
                recording_macro: self.recording.is_some(),
                replay_pending: self.replaying,
            })
        });
        self.publishes += 1;
        self.published = Some(Arc::new(Snapshot {
            seq: self.publishes,
            input_seq: self.input_seq,
            routed_seq: self.input_seq,
            frames: std::iter::once(frame(self.focus_term)).collect(),
            term_route: route,
            ..Snapshot::default()
        }));
    }
}

fn view(id: ViewId, selected: bool) -> Arc<ViewSnap> {
    Arc::new(ViewSnap {
        id,
        geom: ViewGeom::default(),
        selected,
        content: ViewContent::Text(TextView {
            buffer: BufferId::from_wire(wire(1)).unwrap(),
            version: Version(1),
            rows: Vec::new(),
            top_px: 0,
            cursors: Default::default(),
            images: Vec::new(),
        }),
        header: None,
        mode_line: None,
    })
}

fn frame(focus_term: bool) -> FrameSnap {
    FrameSnap {
        id: FrameId::from_wire(wire(1)).unwrap(),
        size_px: (640, 480),
        clear: Rgba::rgb(0, 0, 0),
        title: Arc::from(""),
        views: vec![view(term_view(), focus_term), view(text_view(), !focus_term)],
        dividers: Default::default(),
        echo: Arc::new(EchoSnap {
            rect: RectPx::default(),
            rows: Vec::new(),
            prompt: None,
            over: None,
        }),
        floats: Vec::new(),
        ime: ImeRequest::default(),
        divider: StyleId::DEFAULT,
        vc_bar_width: 2,
        minimize: 0,
        raise: 0,
        activation: None,
        window: ned_display::WindowSpec::default(),
        spinner: None,
        metrics_epoch: 0,
        mode_line: None,
    }
}

struct Ui {
    bypass: Bypass,
    shown: Option<Arc<Snapshot>>,
    seq: InputSeq,
    bypassed: usize,
}

impl Ui {
    fn selected(&self) -> Option<ViewId> {
        let frame = self.shown.as_ref()?.frames.first()?;
        frame.views.iter().find(|v| v.selected).map(|v| v.id)
    }

    fn type_key(&mut self, spec: &str, core: &mut Core) -> bool {
        let key = KeyInput::spec(spec).remove(0);
        let chord = chord_of(&key, &KeyboardOpts::default()).unwrap();
        self.seq = self.seq.next();
        let mut event = InputEvent::Key {
            seq: self.seq,
            key,
            chord: chord.clone(),
            interrupt: None,
            bypassed: false,
            origin: InputOrigin::Interactive,
        };
        // Judged before the PTY write the bypass makes, as the core would route it now.
        let would_route = core.routes_to_pty(&chord);
        let view = self.selected();
        let sent = self
            .bypass
            .dispatch(&mut event, self.shown.as_deref(), view)
            .is_some();
        if sent {
            assert!(
                would_route,
                "`{spec}` went straight to the PTY although the core would not route it there now"
            );
            self.bypassed += 1;
        }
        core.lane.push_back(event);
        sent
    }
}

fn through_the_core(keys: &[&str]) -> (Vec<u8>, String) {
    let pty = Arc::new(Pty::default());
    let mut core = Core::new(Arc::clone(&pty));
    core.publish();
    let mut ui = Ui {
        bypass: Bypass::off(),
        shown: core.published.clone(),
        seq: InputSeq::ZERO,
        bypassed: 0,
    };
    for key in keys {
        ui.type_key(key, &mut core);
        while !core.idle() {
            core.batch(1);
        }
    }
    (pty.bytes(), core.text)
}

/// Timers can move focus between keys, so check each bypass at dispatch time in those runs.
fn interleaved(keys: &[&str], rng: &mut Rng, timers: bool) -> (Vec<u8>, String, usize) {
    let pty = Arc::new(Pty::default());
    let mut core = Core::new(Arc::clone(&pty));
    core.publish();
    let mut ui = Ui {
        bypass: Bypass::new(core.epoch.clone()),
        shown: core.published.clone(),
        seq: InputSeq::ZERO,
        bypassed: 0,
    };
    let mut next = 0;
    while next < keys.len() || !core.idle() {
        match rng.below(if timers { 9 } else { 8 }) {
            0..=2 if next < keys.len() => {
                ui.type_key(keys[next], &mut core);
                next += 1;
            }
            3..=5 => core.batch(1 + rng.below(3)),
            6 | 7 => ui.shown.clone_from(&core.published),
            8 => core.timer(),
            _ => core.batch(1),
        }
    }
    (pty.bytes(), core.text, ui.bypassed)
}

fn stream(rng: &mut Rng, len: usize) -> Vec<&'static str> {
    (0..len).map(|_| KEYS[rng.below(KEYS.len())]).collect()
}

#[test]
fn random_streams_reach_the_pty_as_the_same_bytes_on_both_paths() {
    let mut bypassed = 0;
    for seed in 0..600 {
        let mut rng = Rng::new(seed);
        let len = 1 + rng.below(80);
        let keys = stream(&mut rng, len);
        let (reference, text) = through_the_core(&keys);
        let (bytes, typed, sent) = interleaved(&keys, &mut rng, false);
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            String::from_utf8_lossy(&reference),
            "seed {seed}: {keys:?}"
        );
        assert_eq!(typed, text, "seed {seed}: the text view");
        bypassed += sent;
    }
    assert!(bypassed > 1000, "the bypass took part: {bypassed} keys");
}

#[test]
fn every_bypassed_key_is_one_the_core_would_route_to_the_pty_then() {
    let mut bypassed = 0;
    for seed in 0..600 {
        let mut rng = Rng::new(seed ^ 0x5eed);
        let len = 1 + rng.below(80);
        let keys = stream(&mut rng, len);
        let (_, _, sent) = interleaved(&keys, &mut rng, true);
        bypassed += sent;
    }
    assert!(bypassed > 1000, "the bypass took part: {bypassed} keys");
}
