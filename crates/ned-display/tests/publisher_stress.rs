// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use ned_base::reaper;
use ned_display::{
    FrameSnap, Publisher, Snapshot, StyleId, TermHandle, TermOverlay, TermRows, TermSource, TermState,
    TermView, Urgency, ViewContent, ViewSnap, publish_channel,
};

fn snapshot(seq: u64) -> Snapshot {
    Snapshot {
        seq,
        ..Snapshot::default()
    }
}

#[test]
fn background_batches_wait_for_the_ui_and_input_never_does() {
    let repaints = Arc::new(AtomicU64::new(0));
    let asked = Arc::clone(&repaints);
    let (publisher, subscriber) = publish_channel(
        snapshot(0),
        Arc::new(|| {}),
        Arc::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert!(publisher.should_build(Urgency::Background), "nothing pending");
    publisher.publish(snapshot(1));
    assert!(subscriber.pending());
    assert!(
        !publisher.should_build(Urgency::Background),
        "the UI has not taken snapshot 1"
    );
    assert!(publisher.should_build(Urgency::Input), "input always builds");
    assert_eq!(subscriber.take().seq, 1);
    assert_eq!(
        repaints.load(Ordering::SeqCst),
        1,
        "the take asks for the skipped build"
    );
    assert!(publisher.should_build(Urgency::Background));
}

struct DropProbe(Arc<Mutex<Option<String>>>);

impl TermSource for DropProbe {
    fn extract(&self, _out: &mut TermRows, _full: bool) -> ned_display::Extracted {
        ned_display::Extracted::Same
    }

    fn send_key(&self, _k: &ned_display::KeyInput) -> bool {
        false
    }

    fn send_text(&self, _s: &str) {}
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        *self.0.lock().expect("the probe's lock") = thread::current().name().map(str::to_owned);
    }
}

fn with_terminal(seq: u64, term: TermHandle) -> Snapshot {
    let view = ViewSnap {
        id: Default::default(),
        geom: Default::default(),
        selected: true,
        content: ViewContent::Terminal(TermView {
            preview: false,
            term,
            buffer: ned_base::BufferId::default(),
            cols: 80,
            rows: 24,
            state: TermState::Char,
            overlay: Arc::new(TermOverlay::default()),
        }),
        header: None,
        mode_line: None,
    };
    let frame = FrameSnap {
        id: Default::default(),
        size_px: (640, 480),
        clear: Default::default(),
        title: "probe".into(),
        views: vec![Arc::new(view)],
        dividers: Default::default(),
        echo: Default::default(),
        floats: Vec::new(),
        ime: Default::default(),
        divider: StyleId::DEFAULT,
        vc_bar_width: 2,
        minimize: 0,
        raise: 0,
        activation: None,
        window: ned_display::WindowSpec::default(),
        spinner: None,
        metrics_epoch: 0,
        mode_line: None,
    };
    let mut snapshot = snapshot(seq);
    snapshot.frames.push(frame);
    snapshot
}

#[test]
fn replaced_snapshots_are_freed_on_the_reaper() {
    let (publisher, subscriber): (Publisher, _) =
        publish_channel(snapshot(0), Arc::new(|| {}), Arc::new(|| {}));
    let dropped_on = Arc::new(Mutex::new(None));
    publisher.publish(with_terminal(1, Arc::new(DropProbe(Arc::clone(&dropped_on)))));

    let mut shown = subscriber.take();
    for seq in [2, 3] {
        publisher.publish(snapshot(seq));
        // The UI replaces what it shows and drops its own copy inline: never the last reference.
        let old = std::mem::replace(&mut shown, subscriber.take());
        drop(old);
    }
    assert_eq!(shown.seq, 3);

    reaper::barrier();
    assert_eq!(
        dropped_on.lock().expect("the probe's lock").as_deref(),
        Some("ned-reaper")
    );
}
