// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![cfg(feature = "ghostty")]
#![allow(clippy::unwrap_used, reason = "a test stops at its first broken expectation")]

use std::time::{Duration, Instant};

use fixture::terminal;
use ned_vt::{
    Compression, CompressionPacer, Effects, FrameSink, KittyFlags, MouseAction, MouseButton, MouseEncoding,
    MouseFormat, MouseTracking, PAGE_ROWS, PromptKind, PromptRow, RenderBackend, Screen, ScreenPoint, Scroll,
    SearchStatus, SharedModes, TermConfig, TermSize, TerminalBackend, VtFrame, VtMods, VtMouse,
    VtRenderState, VtTerminal,
};

#[path = "support/fixture.rs"]
mod fixture;

fn feed(terminal: &mut VtTerminal, bytes: &[u8]) -> Effects {
    let mut effects = Effects::default();
    terminal.feed(bytes, &mut effects);
    effects
}

fn frame(terminal: &VtTerminal) -> VtFrame {
    let mut state = VtRenderState::new().unwrap();
    let mut frame = VtFrame::default();
    state.begin_update(terminal).unwrap();
    state.end_update().unwrap();
    state.extract(&mut frame, true).unwrap();
    frame
}

struct View {
    state: VtRenderState,
    frame: VtFrame,
}

impl View {
    fn new() -> Self {
        Self {
            state: VtRenderState::new().unwrap(),
            frame: VtFrame::default(),
        }
    }

    fn update(&mut self, terminal: &VtTerminal) -> bool {
        self.state.begin_update(terminal).unwrap();
        self.state.end_update().unwrap();
        self.state.extract(&mut self.frame, false).unwrap()
    }
}

#[test]
fn clipboard_writes_are_plain_text_within_the_limit() {
    let mut t = terminal(80, 24);
    let effects = feed(&mut t, b"\x1b]52;c;aGVsbG8=\x07");
    assert_eq!(effects.clipboard, ["hello"]);
    let reads = feed(&mut t, b"\x1b]52;c;?\x07");
    assert!(
        reads.clipboard.is_empty() && reads.replies.is_empty(),
        "reads are refused"
    );
}

#[test]
fn secondary_prompts_separate_inputs_without_starting_a_new_command() {
    let mut t = terminal(40, 10);
    feed(&mut t, b"\x1b]133;A\x07$ \x1b]133;B\x07for i in 1 2\r\n");
    let first = t.shell_input();
    let effects = feed(
        &mut t,
        b"\x1b]133;P;k=s\x07> \x1b]133;B\x07do echo $i\r\n\
        \x1b]133;A;k=c\x07more> \x1b]133;B\x07\r\n\
        \x1b]133;P;k=s\x07more> \x1b]133;B\x07done\r\n",
    );
    assert!(effects.prompts.is_empty());
    assert_eq!(t.shell_input(), first);
    assert_eq!(t.shell_prompt_rows(), Some(0..5));
    feed(&mut t, b"\x1b]133;C\x07");
    assert_eq!(
        t.last_shell_command().unwrap().line.as_deref(),
        Some("for i in 1 2\ndo echo $i\n\ndone")
    );
}

#[test]
fn completion_lists_are_not_commands_and_pasted_lines_are() {
    for (input, expected) in [
        ("echo one &&\r\necho two", Some("echo one &&\necho two")),
        (
            "cat <<'EOF'\r\n\x1b]133;P;k=s\x07> \x1b]133;B\x07EOF \r\n\
             \x1b]133;P;k=s\x07> \x1b]133;B\x07>notes.txt\r\n\
             \x1b]133;P;k=s\x07> \x1b]133;B\x07EOF",
            Some("cat <<'EOF'\nEOF \n>notes.txt\nEOF"),
        ),
        (
            "cat <<EOF\r\nEOF \r\nbody\r\nEOF",
            Some("cat <<EOF\nEOF \nbody\nEOF"),
        ),
        (
            "echo one &&\r\n\x1b]133;P;k=s\x07> \x1b]133;B\x07ec\r\necho  ecal\r\n\
          \x1b]133;P;k=s\x07> \x1b]133;B\x07echo two",
            None,
        ),
        (
            "echo one &&\r\n\x1b]133;P;k=s\x07> \x1b]133;B\x07ec\r\
          \x1b]133;P;k=s\x07> \x1b]133;B\x07echo two",
            Some("echo one &&\necho two"),
        ),
    ] {
        let mut t = terminal(40, 10);
        let command = format!("\x1b]133;A\x07$ \x1b]133;B\x07{input}\r\n\x1b]133;C\x07");
        feed(&mut t, command.as_bytes());
        assert_eq!(t.last_shell_command().unwrap().line.as_deref(), expected);
    }
}

#[test]
fn bash_without_a_history_entry_keeps_output_but_not_an_echoed_expansion() {
    for (input, expected) in [
        ("echo ready", Some("echo ready")),
        ("!!\r\necho ready", None),
        ("echo !$ >>rows\r\necho ready >>rows", None),
        (
            "echo one &&\r\n\x1b]133;P;k=s\x07> \x1b]133;B\x07echo two",
            Some("echo one &&\necho two"),
        ),
    ] {
        let mut t = terminal(40, 10);
        let command =
            format!("\x1b]133;A\x07$ \x1b]133;B\x07{input}\r\n\x1b]133;C;bash\x07ready\r\n\x1b]133;D;0\x07");
        feed(&mut t, command.as_bytes());
        let block = t.command_block(None).expect("the output is still marked");
        assert_eq!(block.command.line.as_deref(), expected);
        assert_eq!(block.output.end.row, block.output.start.row + 1);
    }
}

#[test]
fn malformed_marks_do_not_start_commands() {
    let bytes = b"\x1b]133;Cextra\x07";
    for split in 0..=bytes.len() {
        let mut t = terminal(32, 4);
        feed(&mut t, b"\x1b]133;A\x07$ \x1b]133;B\x07");
        feed(&mut t, &bytes[..split]);
        feed(&mut t, &bytes[split..]);
        assert!(t.last_shell_command().is_none());
        assert!(t.shell_input().is_some());
    }
}

#[test]
fn the_full_grapheme_fits_in_an_extracted_cell() {
    let mut t = terminal(20, 2);
    let cluster = format!("𠮷{}", "\u{e0100}".repeat(64));
    feed(&mut t, cluster.as_bytes());
    assert_eq!(frame(&t).row_text(0), cluster);
}

#[test]
fn input_modes_follow_what_programs_set() {
    let mut t = terminal(80, 24);
    let shared = SharedModes::default();
    feed(
        &mut t,
        b"\x1b[?1h\x1b=\x1b[?2004h\x1b[?1004h\x1b[?1002h\x1b[?1006h\x1b[>5u\x1b[?2026h",
    );
    let modes = t.input_modes();
    assert!(modes.app_cursor && modes.app_keypad && modes.bracketed_paste && modes.focus_events);
    assert_eq!(
        (modes.mouse, modes.mouse_format),
        (MouseTracking::Button, MouseFormat::Sgr)
    );
    assert_eq!(
        modes.kitty,
        KittyFlags::DISAMBIGUATE | KittyFlags::REPORT_ALTERNATES
    );
    assert!(modes.sync_output && !modes.legacy_keyboard());
    assert!(shared.publish(modes));
    assert_eq!(shared.load(), modes);
    feed(&mut t, b"\x1b[?2026l\x1b[<u\x1b[>4;2m\x1b[?1049h");
    let modes = t.input_modes();
    assert!(!modes.sync_output && modes.modify_other_keys_2 && modes.alt_screen);
    assert_eq!(t.screen(), Screen::Alternate);
}

#[derive(Default)]
struct Rows(Vec<u16>);

impl FrameSink for Rows {
    fn begin(&mut self, _cols: u16, _rows: u16, _colors: &ned_vt::FrameColors) {}
    fn set_row(&mut self, y: u16, _cells: &[ned_vt::VtCell], _clusters: &ned_vt::RowClusters<'_>) {
        self.0.push(y);
    }
    fn set_cursor(&mut self, _cursor: ned_vt::VtCursor) {}
}

#[test]
fn extraction_hands_out_dirty_rows_only_and_nothing_when_clean() {
    let mut t = terminal(10, 4);
    let mut state = VtRenderState::new().unwrap();
    let update = |t: &VtTerminal, state: &mut VtRenderState| {
        state.begin_update(t).unwrap();
        state.end_update().unwrap();
    };
    update(&t, &mut state);
    let mut all = Rows::default();
    assert!(state.extract(&mut all, false).unwrap());
    assert_eq!(all.0, [0, 1, 2, 3], "a fresh terminal is fully dirty");
    update(&t, &mut state);
    assert!(
        !state.extract(&mut Rows::default(), false).unwrap(),
        "nothing changed"
    );
    feed(&mut t, b"\x1b[3;1Hx");
    update(&t, &mut state);
    let mut dirty = Rows::default();
    assert!(state.extract(&mut dirty, false).unwrap());
    assert!(dirty.0.contains(&2), "the written row: {:?}", dirty.0);
    assert!(
        !dirty.0.contains(&1) && !dirty.0.contains(&3),
        "untouched rows: {:?}",
        dirty.0
    );
}

#[test]
fn output_after_phase_one_waits_for_the_next_update() {
    let mut t = terminal(10, 2);
    feed(&mut t, b"before");
    let mut state = VtRenderState::new().unwrap();
    state.begin_update(&t).unwrap();
    // The PTY can write as soon as the UI releases the lock after phase one.
    feed(&mut t, b"\rafter!");
    state.end_update().unwrap();
    let mut f = VtFrame::default();
    state.extract(&mut f, true).unwrap();
    assert_eq!(f.row_text(0), "before");
    state.begin_update(&t).unwrap();
    state.end_update().unwrap();
    state.extract(&mut f, false).unwrap();
    assert_eq!(f.row_text(0), "after!");
}

#[test]
fn the_byte_cap_bounds_the_scrollback() {
    let mut t = VtTerminal::new(&TermConfig {
        size: TermSize::new(80, 10, 8, 20),
        scrollback_bytes: 0,
        ..TermConfig::default()
    })
    .unwrap();
    for n in 0..5000 {
        feed(&mut t, format!("{n:>79}\r\n").as_bytes());
    }
    let small = t.scrollbar().total;
    t.set_scrollback_bytes(10 << 20).unwrap();
    for n in 0..5000 {
        feed(&mut t, format!("{n:>79}\r\n").as_bytes());
    }
    let large = t.scrollbar().total;
    assert!(small < 2000, "a minimal cap keeps little history: {small} rows");
    assert!(large > small + 3000, "a 10 MB cap keeps more: {large} rows");
}

#[test]
fn a_reflow_with_many_tracked_cells_takes_no_longer_per_cell() {
    const ROWS: u32 = 10_000;
    let mut t = terminal(80, 5);
    let lines: String = (0..ROWS)
        .map(|n| format!("src/main.rs:{n}: error: a message that wraps in a narrower window\r\n"))
        .collect();
    feed(&mut t, lines.as_bytes());
    let cells: Vec<_> = (0..ROWS)
        .map(|row| t.track(ScreenPoint { row, col: 0 }).unwrap())
        .collect();
    for width in [40, 100] {
        let started = Instant::now();
        t.resize(TermSize::new(width, 5, 8, 20), &mut Effects::default())
            .unwrap();
        let took = started.elapsed();
        // Going through every tracked cell for each character takes many seconds.
        assert!(took < Duration::from_secs(1), "{took:?} for {width} columns");
        for n in [0, 1, 4_999, 9_999] {
            let at = t.resolve(cells[n]).unwrap();
            let mut text = String::new();
            t.read_plain_rows(at.row..at.row + 1, false, &mut text).unwrap();
            assert_eq!(at.col, 0);
            assert!(text.starts_with(&format!("src/main.rs:{n}: ")), "{text:?}");
        }
    }
}

#[test]
fn shell_marks_keep_a_limited_number_of_commands_and_bytes() {
    let commands =
        |t: &VtTerminal, newest: u64| (1..=newest).filter(|n| t.numbered_command(*n).is_some()).count();
    let marks = b"\x1b]133;D\x07\x1b]133;C\x07x".repeat(12_000);

    let mut t = terminal(80, 24);
    let newest = feed(&mut t, &marks).prompts.last().unwrap().command;
    let kept = commands(&t, newest);
    assert!((9_000..=10_000).contains(&kept), "{kept}");
    assert!(t.numbered_command(newest).is_some());
    assert!(t.numbered_command(1).is_none());

    // The byte limit counts the directory per command even when the text is shared.
    let mut t = terminal(80, 24);
    feed(
        &mut t,
        format!("\x1b]7;file:///{}\x07", "d".repeat(2_000)).as_bytes(),
    );
    let newest = feed(&mut t, &marks).prompts.last().unwrap().command;
    let kept = commands(&t, newest);
    assert!(kept * 2_000 <= 8 << 20, "{kept}");
    let dir = |n| t.numbered_command(n).unwrap().command.cwd.unwrap();
    assert!(std::sync::Arc::ptr_eq(&dir(newest), &dir(newest - 1)));
}

#[test]
fn an_output_that_lost_its_first_row_never_takes_in_older_rows() {
    let commands = b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07older\r\n\x1b]133;D;0\x07\
        \x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07first\r\nsecond\r\n";
    // The output starts on the fourth row. Scrolling between margins discards their top row.
    let scrolled = |top: u32| {
        let mut t = terminal(20, 8);
        feed(&mut t, commands);
        feed(&mut t, format!("\x1b[{top};8r\x1b[8;1H\r\n").as_bytes());
        t
    };
    let t = scrolled(4);
    let block = t.command_block(None).expect("the running command");
    assert_eq!(
        block.output.start,
        ScreenPoint { row: 3, col: 0 },
        "below its command line"
    );
    let t = scrolled(3);
    assert!(t.command_block(None).is_some(), "only the command line went");
    let mut t = scrolled(3);
    feed(&mut t, b"\r\n");
    assert!(
        t.command_block(None).is_none(),
        "rows of the older command stay above"
    );

    // A banner has no marks of its own. It must still stay out of the first command.
    let mut t = terminal(20, 8);
    feed(
        &mut t,
        b"banner\r\n\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07first\r\nsecond",
    );
    feed(&mut t, b"\x1b[2;8r\x1b[8;1H\r\n\r\n");
    assert!(t.command_block(None).is_none(), "the banner stays above");

    let mut t = scrolled(4);
    feed(&mut t, b"\x1b]133;D;0\x07\x1b[H");
    let block = t.numbered_command(2).expect("the completed command");
    assert_eq!(block.output.start.row, 3, "the cursor has moved since completion");

    // With everything older pruned, the grid's top row is the output's.
    let mut t = VtTerminal::new(&TermConfig {
        size: TermSize::new(20, 4, 8, 20),
        scrollback_bytes: 262_144,
        ..TermConfig::default()
    })
    .unwrap();
    feed(&mut t, commands);
    feed(&mut t, &b"more\r\n".repeat(50_000));
    let block = t.command_block(None).expect("the running command");
    assert_eq!((block.input, block.output.start.row), (None, 0));
}

#[test]
fn a_selection_end_after_the_last_letter_keeps_its_column_on_reflow() {
    // A hard break and an automatic wrap both start "word" on a fresh row.
    for prefix in ["abcdefg\r\n", "0123456789"] {
        let mut t = terminal(10, 5);
        feed(&mut t, format!("{prefix}word\r\n").as_bytes());
        let end = t.track(ScreenPoint { row: 1, col: 4 }).unwrap();
        t.resize(TermSize::new(5, 5, 8, 20), &mut Effects::default())
            .unwrap();
        assert_eq!(t.resolve(end), Some(ScreenPoint { row: 2, col: 4 }));
    }
}

#[test]
fn trailing_selection_pins_clamp_on_the_last_wrapped_row() {
    let mut t = terminal(80, 5);
    feed(&mut t, format!("{}\r\n", "x".repeat(74)).as_bytes());
    let after_text = t.track(ScreenPoint { row: 0, col: 74 }).unwrap();
    let padding = t.track(ScreenPoint { row: 0, col: 79 }).unwrap();
    t.resize(TermSize::new(38, 5, 8, 20), &mut Effects::default())
        .unwrap();
    assert_eq!(t.resolve(after_text), Some(ScreenPoint { row: 1, col: 36 }));
    assert_eq!(t.resolve(padding), Some(ScreenPoint { row: 1, col: 37 }));
}

#[test]
fn a_selection_end_on_a_full_row_does_not_wrap_a_blank_line() {
    for width in [40, 20] {
        let mut t = terminal(80, 5);
        feed(&mut t, format!("{}\r\nnext", "x".repeat(40)).as_bytes());
        let end = t.track(ScreenPoint { row: 0, col: 40 }).unwrap();
        let padding = t.track(ScreenPoint { row: 0, col: 79 }).unwrap();
        t.resize(TermSize::new(width, 5, 8, 20), &mut Effects::default())
            .unwrap();
        let rows = 40 / width;
        let last = ScreenPoint {
            row: u32::from(rows - 1),
            col: width - 1,
        };
        assert_eq!(frame(&t).row_text(rows), "next");
        assert_eq!(t.resolve(end), Some(last));
        assert_eq!(t.resolve(padding), Some(last));
    }
}

#[test]
fn the_next_write_after_a_full_row_still_wraps_on_reflow() {
    let mut t = terminal(80, 5);
    let line = "x".repeat(40);
    feed(&mut t, line.as_bytes());
    let end = t.track(ScreenPoint { row: 0, col: 40 }).unwrap();
    t.resize(TermSize::new(40, 5, 8, 20), &mut Effects::default())
        .unwrap();
    assert_eq!(t.resolve(end), Some(ScreenPoint { row: 0, col: 39 }));
    feed(&mut t, b"next");
    let shown = frame(&t);
    assert_eq!(shown.row_text(0), line);
    assert_eq!(shown.row_text(1), "next");
}

#[test]
fn pastes_are_bracketed_when_asked() {
    let mut t = terminal(20, 4);
    let mut plain = Vec::new();
    VtTerminal::encode_paste(&t.input_modes(), "a\nb", &mut plain);
    assert_eq!(plain, b"a\rb");
    feed(&mut t, b"\x1b[?2004h");
    let mut bracketed = Vec::new();
    VtTerminal::encode_paste(&t.input_modes(), "x\x1b[201~y", &mut bracketed);
    assert!(bracketed.starts_with(b"\x1b[200~") && bracketed.ends_with(b"\x1b[201~"));
    assert!(
        !bracketed[6..bracketed.len() - 6].contains(&0x1b),
        "no ESC inside: {bracketed:?}"
    );
}

#[test]
fn mouse_reports_follow_the_tracking_mode() {
    let mut t = terminal(80, 24);
    let size = t.size();
    let mut mouse = ned_vt::MouseEncoder::new().unwrap();
    let press = VtMouse {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        x: 8.0 * 4.5,
        y: 20.0 * 2.5,
        ..VtMouse::default()
    };
    let motion = VtMouse {
        action: MouseAction::Motion,
        button: None,
        x: 8.0 * 9.5,
        ..press
    };
    let mut out = Vec::new();
    assert!(
        !mouse.encode(&t.input_modes(), size, &press, &mut out).unwrap(),
        "not tracking"
    );
    feed(&mut t, b"\x1b[?1000h\x1b[?1006h");
    let modes = t.input_modes();
    assert!(mouse.encode(&modes, size, &press, &mut out).unwrap());
    assert_eq!(out, b"\x1b[<0;5;3M");
    out.clear();
    assert!(
        !mouse.encode(&modes, size, &motion, &mut out).unwrap(),
        "no motion under 1000"
    );
    feed(&mut t, b"\x1b[?1003h");
    let any = t.input_modes();
    assert!(mouse.encode(&any, size, &motion, &mut out).unwrap());
    assert_eq!(out, b"\x1b[<32;10;3M", "motion with the left button held");
    out.clear();
    let release = VtMouse {
        action: MouseAction::Release,
        mods: VtMods::CTRL,
        ..press
    };
    assert!(mouse.encode(&any, size, &release, &mut out).unwrap());
    assert_eq!(out, b"\x1b[<16;5;3m");
}

#[test]
fn two_render_states_of_one_terminal_both_see_its_changes() {
    let mut t = terminal(10, 3);
    let (mut first, mut second) = (View::new(), View::new());
    first.update(&t);
    second.update(&t);
    feed(&mut t, b"\x1b[2;1Hhello");
    assert!(first.update(&t));
    assert!(second.update(&t), "the second view rebuilds");
    feed(&mut t, b"\rworld");
    assert!(second.update(&t));
    assert!(first.update(&t), "and so does the first");
    for view in [&first, &second] {
        assert_eq!(view.frame.row_text(1), "world");
        assert_eq!(view.frame.cursor.col, 5);
    }
}

#[test]
fn an_update_stays_open_through_a_resize_until_it_ends_or_the_screen_is_cleared() {
    for (after, open) in [
        ("more", true),
        ("\x1b[2K\x1b[H", true),
        ("\x1b[3J", true),
        ("\x1b[?2J", true), // Selective erase can leave protected cells.
        ("\x1b[?2026l", false),
        ("\x1b[?25h\x1b[?2026;25l", false),
        ("\x1b[2J", false),
        ("\x1bc", false),
        ("\x1b[?2026l\x1b[?2026h", true),
    ] {
        let mut t = terminal(80, 24);
        assert!(!t.update_open());
        feed(&mut t, b"\x1b[?2026h\x1b[2Jhalf");
        t.resize(TermSize::new(81, 24, 8, 20), &mut Effects::default())
            .unwrap();
        t.resize(TermSize::new(80, 24, 8, 20), &mut Effects::default())
            .unwrap();
        assert!(t.update_open());
        for byte in after.bytes() {
            feed(&mut t, &[byte]);
        }
        assert_eq!(t.update_open(), open, "{after:?}");
    }
}

#[test]
fn mouse_positions_and_sizes_that_do_not_convert_are_clamped() {
    let mut t = terminal(80, 24);
    let size = t.size();
    let mut mouse = ned_vt::MouseEncoder::new().unwrap();
    let release = |x, y| VtMouse {
        action: MouseAction::Release,
        button: Some(MouseButton::Left),
        x,
        y,
        ..VtMouse::default()
    };
    let mut report = |modes, size, event: &VtMouse| {
        let mut out = Vec::new();
        mouse.encode(&modes, size, event, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    feed(&mut t, b"\x1b[?1002h\x1b[?1006h");
    let cells = t.input_modes();
    let cases = [
        ((f32::NAN, 30.0), "\x1b[<0;1;2m"),
        ((f32::INFINITY, 30.0), "\x1b[<0;1;2m"),
        ((30.0, f32::NEG_INFINITY), "\x1b[<0;4;1m"),
        ((1.0e10, 30.0), "\x1b[<0;80;2m"),
        ((-1.0e10, 1.0e10), "\x1b[<0;1;24m"),
    ];
    for ((x, y), expected) in cases {
        assert_eq!(
            report(cells, size, &release(x, y)),
            expected,
            "cells at ({x}, {y})"
        );
    }
    feed(&mut t, b"\x1b[?1016h");
    let pixels = t.input_modes();
    let cases = [
        ((f32::NAN, 30.0), "\x1b[<0;0;30m"),
        ((1.0e10, -1.0e10), "\x1b[<0;524280;-1310700m"),
    ];
    for ((x, y), expected) in cases {
        assert_eq!(
            report(pixels, size, &release(x, y)),
            expected,
            "pixels at ({x}, {y})"
        );
    }
    let empty = TermSize {
        cols: 0,
        rows: 0,
        cell_width: 0,
        cell_height: 0,
    };
    assert_eq!(
        report(cells, empty, &release(5.0, 5.0)),
        "\x1b[<0;1;1m",
        "an empty grid is one cell"
    );
}

#[test]
fn prompt_marks_keep_their_row_when_the_same_feed_prunes() {
    let mut t = VtTerminal::new(&TermConfig {
        size: TermSize::new(80, 10, 8, 20),
        scrollback_bytes: 2 << 20,
        ..TermConfig::default()
    })
    .unwrap();
    for n in 0..20_000 {
        feed(&mut t, format!("filler {n}\r\n").as_bytes());
    }
    let kept = t.scrollbar().total;
    let mut slice = b"\x1b]133;A\x07$ marked\r\n".to_vec();
    let after = kept / 2;
    for n in 0..after {
        slice.extend(format!("out {n}\r\n").as_bytes());
    }
    let effects = feed(&mut t, &slice);
    assert!(
        t.scrollbar().total < kept + after,
        "the feed pruned rows above the mark"
    );
    let at = effects.prompts[0].at.expect("the mark's row was kept");
    let mut text = String::new();
    t.read_plain_rows(at.row..at.row + 1, false, &mut text).unwrap();
    assert_eq!((text.as_str(), at.col), ("$ marked\n", 0));
    let mut slice = b"\x1b]133;D;0\x07".to_vec();
    for n in 0..kept * 2 {
        slice.extend(format!("more {n}\r\n").as_bytes());
    }
    let effects = feed(&mut t, &slice);
    assert_eq!(effects.prompts[0].kind, PromptKind::CommandEnd { exit: Some(0) });
    assert_eq!(effects.prompts[0].at, None, "its row was pruned in the same feed");
}

fn read_all(t: &VtTerminal, unwrap: bool) -> (String, Vec<u32>) {
    let total = u32::try_from(t.scrollbar().total).unwrap();
    let (mut text, mut reads, mut row) = (String::new(), Vec::new(), 0);
    while row < total {
        let read = t
            .read_plain_rows(row..row + PAGE_ROWS, unwrap, &mut text)
            .unwrap();
        assert!(read > 0, "row {row} of {total}");
        reads.push(read);
        row += read;
    }
    (text, reads)
}

#[test]
fn a_wrapped_line_across_a_page_boundary_joins_when_unwrapped() {
    let mut t = terminal(10, 4);
    for n in 0..255 {
        feed(&mut t, format!("{n}\r\n").as_bytes());
    }
    feed(&mut t, b"0123456789abcd\r\n\r\n\r\nend");
    assert!(t.row_facts(255).unwrap().soft_wrapped);
    let (text, _) = read_all(&t, true);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 259, "one line per row that starts one");
    assert_eq!(lines[254], "254");
    assert_eq!(&lines[255..], ["0123456789abcd", "", "", "end"]);
}

fn mixed_history() -> VtTerminal {
    let mut t = terminal(160, 10);
    for n in 0..1_500 {
        let line = match n % 7 {
            0 => format!("\x1b]133;A\x07$ \x1b]133;B\x07command {n}\r\n\x1b]133;C\x07"),
            3 => format!("{}\r\n", "w".repeat(170 + n % 150)),
            5 => format!("\x1b]8;;https://example.com/{n}\x1b\\link\x1b]8;;\x1b\\ {n}\r\n"),
            _ => format!("output line {n}\r\n"),
        };
        feed(&mut t, line.as_bytes());
    }
    t
}

#[test]
fn reads_stop_at_storage_pages_and_cover_every_row_once() {
    let t = mixed_history();
    let total = u32::try_from(t.scrollbar().total).unwrap();
    let (pages, reads) = read_all(&t, false);
    assert!(
        reads.iter().rev().skip(1).any(|&read| read < PAGE_ROWS),
        "a read ended at a storage page: {reads:?}"
    );
    let mut rows = String::new();
    for row in 0..total {
        t.read_plain_rows(row..row + 1, false, &mut rows).unwrap();
    }
    assert_eq!(pages, rows);
    let mut facts = Vec::new();
    let mut row = 0;
    while row < total {
        let count = t.read_row_facts(row..total, &mut facts).unwrap();
        assert!(count > 0);
        row += count;
    }
    let single: Vec<_> = (0..total).map(|row| t.row_facts(row).unwrap()).collect();
    assert_eq!(facts, single);
    assert!(single.iter().any(|f| f.soft_wrapped) && single.iter().any(|f| f.hyperlink));
    assert!(single.iter().any(|f| f.prompt == PromptRow::Prompt));
}

#[test]
fn pages_restored_by_reads_are_compressed_again_once_reads_stop() {
    let mut t = terminal(160, 48);
    for n in 0..20_000 {
        feed(
            &mut t,
            format!("{n:>6} the quick brown fox jumps over the lazy dog\r\n").as_bytes(),
        );
    }
    let mut pacer = CompressionPacer::default();
    let mut now = Instant::now();
    loop {
        if pacer.due(t.compression_activity(), now) {
            assert_ne!(pacer.step(now, || t.compress_step()), Compression::Unsupported);
        }
        let Some(next) = pacer.next_step() else {
            break;
        };
        now = next;
    }
    let compressed = t.compression_activity();
    t.read_cells(ScreenPoint { row: 1, col: 1 }, 4, &mut String::new())
        .unwrap();
    assert_ne!(
        t.compression_activity(),
        compressed,
        "a partial command row counts"
    );
    read_all(&t, false);
    assert_ne!(t.compression_activity(), compressed, "reads count");
    assert_eq!(t.compression_activity().output, compressed.output);
    assert!(
        !pacer.due(t.compression_activity(), now),
        "not while reads may go on"
    );
    let settled = pacer.next_step().expect("a wake time once reads settle");
    assert!(settled >= now + CompressionPacer::READ_QUIET);
    assert!(pacer.due(t.compression_activity(), settled));
    assert_ne!(
        pacer.step(settled, || t.compress_step()),
        Compression::Unsupported
    );
}

#[test]
fn search_matches_on_the_viewport_have_their_screen_positions() {
    let mut t = terminal(20, 4);
    for n in 0..50 {
        feed(&mut t, format!("item {n}\r\n").as_bytes());
    }
    t.scroll_viewport(Scroll::Row(10));
    t.search("ITEM 1").unwrap();
    let mut viewport = Vec::new();
    loop {
        viewport.clear();
        if t.search_step(64, &mut viewport).unwrap() == SearchStatus::Complete {
            break;
        }
    }
    let mut rows: Vec<_> = viewport.iter().map(|(start, _)| start.row).collect();
    rows.sort_unstable();
    assert_eq!(rows, [1, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
    for (start, end) in &viewport {
        assert_eq!(
            (start.col, end.row, end.col),
            (0, start.row, 5),
            "{start:?}–{end:?}"
        );
    }
}
