// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{BufferId, Version};
use ned_code::format::{apply_formatted, snapshot};
use ned_core::CmdError;

const TEXT: &str = "fn main() {\nlet x = 1;\n    let y = 2;\n}\n";
const FORMATTED: &str = "fn main() {\n    let x = 1;\n    let y = 2;\n}\n";

fn harness() -> (Harness, BufferId) {
    with_text(TEXT)
}

fn with_text(text: &str) -> (Harness, BufferId) {
    let mut h = Harness::new(HarnessOpts {
        files: vec![("src/main.rs".to_owned(), text.to_owned())],
        ..HarnessOpts::default()
    })
    .expect("a harness");
    h.keys("C-x C-f");
    h.type_text("src/main.rs");
    h.keys("RET");
    h.settle();
    let b = h
        .update(|cx| cx.editor().buffers.by_name("main.rs"))
        .expect("the file's buffer");
    (h, b)
}

fn version(h: &mut Harness, b: BufferId) -> Version {
    h.update(|cx| cx.editor().buffers.get(b).map(|buffer| buffer.version()))
        .expect("the buffer")
}

fn try_format(h: &mut Harness, b: BufferId, at: Version, formatted: &str) -> Result<(), CmdError> {
    let formatted = formatted.to_owned();
    let done = h
        .run("format", move |core| async move {
            apply_formatted(&core, b, at, formatted).await
        })
        .expect("the formatting ran");
    h.settle();
    done
}

fn format(h: &mut Harness, b: BufferId, at: Version, formatted: &str) {
    try_format(h, b, at, formatted).expect("the formatting succeeds");
}

#[test]
fn a_blank_formatter_result_cannot_erase_code() {
    let (mut h, b) = harness();
    let at = version(&mut h, b);
    assert!(try_format(&mut h, b, at, "  \n").is_err());
    assert_eq!(h.buffer("main.rs"), TEXT);
    assert_eq!(version(&mut h, b), at);
}

#[test]
fn an_external_snapshot_cannot_replace_text_after_a_mode_change() {
    let (mut h, b) = harness();
    let at = h.update(|cx| snapshot(cx.editor(), b)).expect("snapshot");
    h.update(|cx| {
        let ed = cx.editor();
        let mode = ned_core::mode::named(ed, "text").expect("text mode");
        let buffer = ed.buffers.get_mut(b).expect("test buffer");
        assert_ne!(buffer.major, mode);
        buffer.major = mode;
    });
    assert_eq!(version(&mut h, b), at);
    assert!(try_format(&mut h, b, at, FORMATTED).is_err());
    assert_eq!(h.buffer("main.rs"), TEXT);
}

#[test]
fn snapshots_with_different_sources_at_one_version_are_ambiguous() {
    let (mut h, b) = harness();
    let at = h.update(|cx| snapshot(cx.editor(), b)).expect("snapshot");
    let original = h.update(|cx| {
        let ed = cx.editor();
        let mode = ned_core::mode::named(ed, "text").expect("text mode");
        let buffer = ed.buffers.get_mut(b).expect("test buffer");
        std::mem::replace(&mut buffer.major, mode)
    });
    assert_eq!(h.update(|cx| snapshot(cx.editor(), b)), Some(at));
    assert!(try_format(&mut h, b, at, FORMATTED).is_err());
    // Other buffers can evict the stored text without changing this buffer's version.
    h.update(|cx| {
        use ned_core::buffer::{BufferKind, BufferSpec};
        let ed = cx.editor();
        for index in 0..16 {
            let other = ed.create_buffer(BufferSpec::new(&format!("other-{index}"), BufferKind::Special));
            snapshot(ed, other).expect("other snapshot");
        }
    });
    assert!(try_format(&mut h, b, at, FORMATTED).is_err());
    h.update(|cx| cx.editor().buffers.get_mut(b).expect("test buffer").major = original);
    assert_eq!(h.update(|cx| snapshot(cx.editor(), b)), Some(at));
    assert!(try_format(&mut h, b, at, FORMATTED).is_err());
    assert_eq!(h.buffer("main.rs"), TEXT);

    h.keys("M->").type_text("// new version\n").settle();
    let next = h.update(|cx| snapshot(cx.editor(), b)).expect("new snapshot");
    assert_ne!(next, at);
    let fresh = format!("{FORMATTED}// new version\n");
    format(&mut h, b, next, &fresh);
    assert_eq!(h.buffer("main.rs"), fresh);
}

#[test]
fn an_overlapping_edit_is_reported_to_the_formatter_caller() {
    let (mut h, b) = harness();
    let at = h.update(|cx| snapshot(cx.editor(), b)).unwrap();
    h.keys("M-<");
    h.type_text("// note\n");
    h.settle();
    assert!(try_format(&mut h, b, at, &TEXT.replace("fn", "pub fn")).is_err());
    assert_eq!(h.buffer("main.rs"), format!("// note\n{TEXT}"));
}

#[test]
fn an_output_for_an_unknown_older_text_is_refused() {
    let (mut h, b) = harness();
    let at = version(&mut h, b);
    h.keys("M->");
    h.type_text("// typed\n");
    h.settle();
    assert!(
        try_format(&mut h, b, at, FORMATTED).is_err(),
        "refused, not dropped silently"
    );
    assert_eq!(h.buffer("main.rs"), format!("{TEXT}// typed\n"));
}

#[test]
fn making_a_buffer_read_only_while_formatting_preserves_its_text() {
    let (mut h, b) = harness();
    let at = version(&mut h, b);
    h.update(|cx| {
        cx.editor()
            .buffers
            .get_mut(b)
            .expect("test buffer")
            .flags
            .insert(ned_core::buffer::BufferFlags::READ_ONLY)
    });
    assert!(try_format(&mut h, b, at, FORMATTED).is_err());
    assert_eq!(h.buffer("main.rs"), TEXT);
}

#[test]
fn formatting_preserves_a_guarded_range_and_can_change_unlocked_text() {
    use ned_text::{SpanKeys, SpanPatch, SpanProps};

    let (mut h, b) = harness();
    h.update(|cx| {
        cx.edit(b)
            .expect("file buffer")
            .set_span(
                3..7,
                SpanPatch {
                    keys: SpanKeys::READ_ONLY,
                    props: SpanProps {
                        read_only: Some(true),
                        ..SpanProps::default()
                    },
                },
            )
            .expect("guard the function name");
    });
    let at = version(&mut h, b);
    assert!(try_format(&mut h, b, at, &TEXT.replace("main", "start")).is_err());
    assert_eq!(h.buffer("main.rs"), TEXT);
    format(&mut h, b, at, FORMATTED);
    assert_eq!(h.buffer("main.rs"), FORMATTED);
}

#[test]
fn concurrent_outputs_keep_their_shared_snapshot() {
    let (mut h, b) = harness();
    let at = h.update(|cx| snapshot(cx.editor(), b)).unwrap();
    assert_eq!(h.update(|cx| snapshot(cx.editor(), b)), Some(at));
    h.keys("M->");
    h.type_text("// typed\n");
    h.settle();
    format(&mut h, b, at, TEXT);
    format(&mut h, b, at, FORMATTED);
    assert_eq!(h.buffer("main.rs"), format!("{FORMATTED}// typed\n"));
}

#[test]
fn a_joined_formatter_change_preserves_cursors_inside_one_run() {
    let (mut h, b) = with_text(&"abc\n".repeat(5000));
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(b).unwrap();
        let sels = &mut ed.views.get_mut(view).unwrap().sels;
        sels.set(0, ned_text::Selection::at(2));
        let primary = sels.add(ned_text::Selection::at(6));
        sels.set_primary(primary);
    });
    let at = version(&mut h, b);
    format(&mut h, b, at, &"zzbc\n".repeat(5000));
    h.update(|cx| {
        let ed = cx.editor();
        let view = ed.view_showing(b).unwrap();
        let sels = &ed.views.get(view).unwrap().sels;
        assert_eq!(sels.as_slice().iter().map(|s| s.head).collect::<Vec<_>>(), [3, 8]);
        assert_eq!(sels.primary().head, 8);
    });
}

#[test]
fn a_joined_formatter_change_keeps_the_guard_of_text_between_its_edits() {
    use ned_text::{SpanKeys, SpanPatch, SpanProps};

    let (mut h, b) = with_text(&"abc\n".repeat(5000));
    h.update(|cx| {
        cx.edit(b)
            .expect("file buffer")
            .set_span(
                2..3,
                SpanPatch {
                    keys: SpanKeys::READ_ONLY,
                    props: SpanProps {
                        read_only: Some(true),
                        ..SpanProps::default()
                    },
                },
            )
            .expect("guard the first c");
    });
    let at = version(&mut h, b);
    format(&mut h, b, at, &"zzbc\n".repeat(5000));
    assert_eq!(h.buffer("main.rs"), "zzbc\n".repeat(5000));
    let refused = h.update(|cx| ned_core::edit::readonly::user_range(cx.editor(), b, &(3..4)));
    assert!(refused.is_err(), "the c is still guarded");
}
