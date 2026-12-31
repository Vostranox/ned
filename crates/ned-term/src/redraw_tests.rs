// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_app::headless::Harness;
use ned_base::{BufferId, TermId};
use ned_core::runtime::service_lane;
use ned_core::term::{TermViewSource, TermWaker};
use ned_display::{Extracted, TermHandle, TermRows, TermSource};
use ned_proc::{OutputBatch, OutputSink, OutputStream};
use ned_vt::{Backend, TermConfig, TerminalBackend};
use tokio_util::bytes::Bytes;

use crate::pty_handler::PtySink;
use crate::record::{Links, TerminalShared};

struct Terminal {
    sink: PtySink,
    shared: Arc<TerminalShared>,
    _services: tokio::runtime::Runtime,
}

impl Terminal {
    fn draft_ready(&self) -> bool {
        self.shared
            .with_backend(|vt| crate::manager::draft_ready(vt, true))
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.sink.batch(OutputBatch {
            stream: OutputStream::Pty,
            bytes: Bytes::copy_from_slice(bytes),
        });
    }
}

fn terminal() -> Terminal {
    let services = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("services runtime");
    let vt = Backend::new(&TermConfig::default()).expect("terminal");
    let shared = TerminalShared::new(
        TermId::default(),
        vt,
        Links {
            core: service_lane().0,
            rt: services.handle().clone(),
            waker: TermWaker::inert(),
            drain: |_, _| {},
        },
    );
    shared.set_visible(true);
    let sink = PtySink::new(Arc::clone(&shared), Path::new("."), false, false);
    Terminal {
        sink,
        shared,
        _services: services,
    }
}

#[test]
fn a_restored_history_and_startup_banner_do_not_count_as_the_shell_prompt() {
    let mut term = terminal();
    term.shared.feed_first(b"saved output\r\n".to_vec());
    term.shared.feed_queued_first();
    assert!(term.shared.content_seq() > 0);
    term.feed(b"PowerShell");
    assert!(!term.draft_ready());
    term.feed(b" startup banner\r\n$ ");
    assert!(!term.draft_ready());
    term.feed(b"\r\n\x1b]133;A\x07PS> \x1b]133;");
    assert!(!term.draft_ready());
    term.feed(b"B\x07");
    assert!(term.draft_ready());
}

#[test]
fn synchronized_output_releases_on_esu_or_timeout() {
    let mut term = terminal();
    let mut rows = TermRows::default();
    term.feed(b"old");
    assert_eq!(term.shared.extract(&mut rows, true), Extracted::Rows);
    let start = Instant::now();
    term.feed(b"\x1b[?20");
    term.feed(b"26h\x1b[H\x1b[2J");
    let until = term.shared.redraw_deadline().expect("BSU");
    let delay = Duration::from_millis(150);
    assert!((start + delay..=Instant::now() + delay).contains(&until));
    term.feed(b"new");
    assert_eq!(
        term.shared.redraw_deadline(),
        Some(until),
        "text cannot extend the timeout"
    );
    assert_ne!(
        term.shared
            .extract_at(&mut rows, true, until - Duration::from_nanos(1)),
        Extracted::Rows
    );
    assert_eq!(rows.row_text(0), "old");
    term.feed(b"\x1b[?2026l");
    assert_eq!(term.shared.redraw_deadline(), None);
    assert_eq!(term.shared.extract(&mut rows, false), Extracted::Rows);
    assert_eq!(rows.row_text(0), "new");

    term.feed(b"\x1b[?2026h!");
    let until = term.shared.redraw_deadline().expect("another BSU");
    assert_ne!(
        term.shared
            .extract_at(&mut rows, false, until - Duration::from_nanos(1)),
        Extracted::Rows
    );
    assert_eq!(term.shared.extract_at(&mut rows, false, until), Extracted::Rows);
    assert_eq!(rows.row_text(0), "new!");
}

fn show_with_preview(h: &mut Harness, handle: TermHandle) -> BufferId {
    use ned_core::buffer::BufferSpec;
    use ned_core::term::ScreenPreview;
    use ned_core::view::float::{self, FloatAnchor};
    use ned_display::TermState;

    h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().unwrap();
        let buffer = ed.views[ed.focused_view(frame).unwrap()].buffer;
        ed.buffers.get_mut(buffer).unwrap().ext.insert(TermViewSource {
            handle,
            state: TermState::Char,
            overlay: Arc::default(),
            title: None,
            cursor: None,
        });
        let pane = ed.create_buffer(BufferSpec::scratch("preview"));
        ed.buffers
            .get_mut(pane)
            .unwrap()
            .ext
            .insert(ScreenPreview(buffer));
        float::open_sized(ed, frame, pane, FloatAnchor::Frame, float::Z_PICKER, (8, 2)).unwrap();
        buffer
    })
}

#[test]
fn hiding_and_showing_the_cursor_keeps_the_preview_in_place() {
    let mut h = Harness::new(Default::default()).expect("editor");
    let mut term = terminal();
    term.feed(b"CHECKING");
    show_with_preview(&mut h, term.shared.clone());
    h.record_screens();
    term.feed(b"\x1b[?25l");
    h.update(|cx| cx.editor().message("hidden"));
    term.feed(b"\x1b[?25h");
    h.update(|cx| cx.editor().message("shown"));
    let frames = h.screens();
    assert!(frames.iter().any(|s| s.contains("hidden")));
    assert!(frames.iter().any(|s| s.contains("shown")));
    for screen in frames {
        assert_eq!(screen.matches("CHECKING").count(), 2, "{screen}");
    }

    // Scrolling the cursor out of the viewport leaves the preview anchored at the bottom.
    term.feed(b"\x1b[24;1Htail\r\n");
    term.shared
        .with_backend(|vt| vt.scroll_viewport(ned_vt::Scroll::Top));
    let screen = h.screen();
    assert_eq!(screen.matches("CHECKING").count(), 1, "{screen}");
    assert!(screen.contains("tail"), "{screen}");
}

#[test]
fn a_narrower_window_clips_the_last_grid_while_the_engine_is_busy() {
    use ned_display::UiMsg;

    let mut h = Harness::new(Default::default()).expect("editor");
    let mut term = terminal();
    term.feed(b"CHECKING\x1b[1;60HOUTSIDE");
    show_with_preview(&mut h, term.shared.clone());
    assert_eq!(h.screen().matches("OUTSIDE").count(), 1);
    let frame = h.snapshot().frames[0].id;
    term.shared.with_backend(|_| {
        h.send(UiMsg::Resize {
            frame,
            size_px: (40 * 8, 24 * 20),
            scale: 1.0,
        });
        let screen = h.screen();
        assert_eq!(screen.matches("CHECKING").count(), 2, "{screen}");
        assert!(!screen.contains("OUTSIDE"), "{screen}");
    });
}

#[test]
fn headless_keys_reuse_an_unchanged_grid_after_the_first_screen_read() {
    use ned_display::KeyInput;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct QuietTerminal {
        requests: Mutex<Vec<bool>>,
    }

    impl TermSource for QuietTerminal {
        fn extract(&self, out: &mut TermRows, full: bool) -> Extracted {
            self.requests.lock().push(full);
            if !full {
                return Extracted::Same;
            }
            out.resize(80, 24);
            out.row_mut(0)[0].ch = 'Q';
            Extracted::Rows
        }

        fn send_key(&self, _: &KeyInput) -> bool {
            false
        }

        fn send_text(&self, _: &str) {}
    }

    let mut h = Harness::new(Default::default()).expect("editor");
    let term = Arc::new(QuietTerminal::default());
    show_with_preview(&mut h, term.clone());
    h.keys("x");
    assert!(term.requests.lock().is_empty(), "no screen requested yet");
    assert_eq!(h.screen().lines().filter(|line| *line == "Q").count(), 2);
    assert_eq!(term.requests.lock().as_slice(), &[true]);
    h.keys("y");
    assert!(term.requests.lock().len() > 1, "the key prompted a presentation");
    assert_eq!(h.screen().lines().filter(|line| *line == "Q").count(), 2);
    let requests = term.requests.lock();
    assert_eq!(requests.iter().filter(|&&full| full).count(), 1, "{requests:?}");
}

#[test]
fn recording_a_refresh_while_the_grid_is_busy_keeps_the_window_and_preview() {
    let mut h = Harness::new(Default::default()).expect("editor");
    let mut term = terminal();
    term.feed(b"STARTING");
    let buffer = show_with_preview(&mut h, term.shared.clone());
    assert_eq!(h.screen().matches("STARTING").count(), 2);
    term.feed(b"\rCHECKING");
    h.update(|cx| cx.editor().message("ready"));

    // Both the first sample and a new presentation must survive a missed try_lock.
    term.shared.with_backend(|_| {
        h.record_screens();
        h.update(|cx| cx.editor().message("refresh"));
        assert_eq!(h.screen().matches("CHECKING").count(), 2);
    });
    let frames = h.screens();
    assert!(frames.iter().skip(1).any(|s| s.contains("refresh")));
    for screen in frames {
        assert_eq!(screen.matches("CHECKING").count(), 2, "{screen}");
    }

    term.feed(b"\x1b[H\x1b[2JFINISHED");
    let mut probe = TermRows::default();
    assert!(term.shared.copy(&mut probe));
    assert_eq!(probe.row_text(0), "FINISHED");
    assert_eq!(h.screen().matches("FINISHED").count(), 2);
    let mut next = terminal();
    next.shared.with_backend(|_| {
        h.update(|cx| {
            let b = cx.editor().buffers.get_mut(buffer).unwrap();
            b.ext.get_mut::<TermViewSource>().unwrap().handle = next.shared.clone();
        });
        assert!(!h.screen().contains("FINISHED"), "a restart has a new source");
    });
    next.feed(b"NEW");
    assert_eq!(h.screen().matches("NEW").count(), 2);
    next.feed(b"\x1b[?2026h\x1b[H\x1b[2J\x1b[?2026l");
    assert!(!h.screen().contains("NEW"), "a completed clear is visible");
}

#[test]
fn a_title_between_clear_and_repaint_keeps_the_previous_grid() {
    let mut term = terminal();
    let mut rows = TermRows::default();
    term.feed(b"CHECKING");
    assert_eq!(term.shared.extract(&mut rows, true), Extracted::Rows);

    term.feed(b"\x1b[H\x1b[2J");
    let until = term.shared.redraw_deadline().expect("clear");
    term.feed(b"\x1b]0;new title\x07");
    assert_eq!(term.shared.redraw_deadline(), Some(until));
    let before = until - Duration::from_nanos(1);
    assert_eq!(term.shared.extract_at(&mut rows, true, before), Extracted::Same);
    assert_eq!(rows.row_text(0), "CHECKING");

    term.feed(b"READY");
    assert_eq!(term.shared.redraw_deadline(), None);
    assert_eq!(term.shared.extract_at(&mut rows, false, before), Extracted::Rows);
    assert_eq!(rows.row_text(0), "READY");

    term.feed(b"\x1b[H\x1b[2J");
    let until = term.shared.redraw_deadline().expect("clear without a repaint");
    assert_eq!(term.shared.extract_at(&mut rows, false, until), Extracted::Rows);
    assert_eq!(rows.row_text(0), "");
}

#[test]
fn the_first_prompt_character_can_span_reads() {
    let mut term = terminal();
    term.feed(b"old prompt");
    term.feed(b"\x1b[H\x1b[2J\xf0");
    let hold = term
        .shared
        .redraw_deadline()
        .expect("the clear is still incomplete");
    term.feed(b"\x9f\x90");
    assert_eq!(term.shared.redraw_deadline(), Some(hold));
    term.feed(b"\x9a");
    assert_eq!(term.shared.redraw_deadline(), None);
    let mut rows = TermRows::default();
    assert_eq!(term.shared.extract(&mut rows, true), Extracted::Rows);
    assert_eq!(rows.row_text(0), "🐚");
}
