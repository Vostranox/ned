// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(dead_code, reason = "each test target uses the helpers it needs")]

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts, ext};
use ned_base::{BufferId, ColumnUnit};
use ned_core::OwnerClass;
use ned_core::value::Value;
use ned_display::{ClipReply, ClipRequest, ClipRequests, ClipSelection, TermState, UiMsg, clipboard_channel};
use ned_lua::{UnitOptions, unit};
use ned_term::manager::{self, Placement, TermKind, TermSpec};

pub(crate) const LIMIT: Duration = Duration::from_secs(10);

pub(crate) fn harness() -> Harness {
    Harness::new(HarnessOpts {
        services: ext::services("term"),
        ..HarnessOpts::default()
    })
    .expect("a harness")
}

/// Lets the initial focus read finish before holding the reads issued by commands.
pub(crate) fn hold_clipboard(h: &mut Harness) -> ClipRequests {
    h.update(|cx| ned_core::clipboard::focus_changed(cx, true));
    let (client, requests) = clipboard_channel();
    h.send(UiMsg::Clipboard(client));
    requests
}

#[track_caller]
pub(crate) fn clipboard_read(requests: &ClipRequests, expected: ClipSelection) -> ClipReply {
    let Some(ClipRequest::Read { selection, reply, .. }) = requests.try_recv() else {
        panic!("expected a pending clipboard read");
    };
    assert_eq!(selection, expected);
    reply
}

pub(crate) fn program_is(path: &std::ffi::OsStr, name: &str) -> bool {
    let file = std::path::Path::new(path).file_name().unwrap_or(path);
    file == name || file.eq_ignore_ascii_case(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

pub(crate) fn engine(h: &mut Harness) -> bool {
    ext::term::call(h, "engine", Vec::new()).expect("the engine") == Value::Str(Arc::from("ghostty"))
}

/// Normal-state motions used in copy mode. The terminal area supplies the copy and char maps.
pub(crate) fn copy_keys(h: &Harness) {
    let source = br#"
        ned.opt.terminal.line_mode = true
        ned.opt.keys.key_hints = false
        ned.opt.keys.leader_alt = "M-m"
        ned.modal.initial_state { plain = "normal", text = "normal", code = "normal" }
        ned.keymap.set_many("normal", {
            h = "move.left", a = "move.down", e = "move.up", i = "move.right",
            j = "move.visual_line_start", o = "move.visual_line_end",
            c = "move.word_forward", d = "move.word_backward",
            ["("] = "view.half_page_down", [")"] = "view.half_page_up",
            ["g e"] = "move.buffer_start", n = "mark.set", p = "select.word",
            k = "select.line", v = "select.rectangle_toggle", ["8"] = "cursors.mark_next",
            t = "modal.insert", ESC = "keyboard.quit_dwim",
            ["<remap> <edit.self_insert>"] = "undefined",
        })
        ned.keymap.set_many("global", {
            ["C-x ,"] = { cmd = "locus.next", repeats = false },
            ["C-M-e"] = "move.buffer_start", ["M-m"] = ned.keymap.ref("leader"),
        })
        ned.keymap.set("global-override", "C-d", "window.other")
        ned.keymap.set("leader:terminal-input", "[", "terminal.copy_mode")
        ned.keymap.set_many("terminal-copy", { ["<"] = "terminal.space_word_forward", l = "terminal.copy_region" })
        ned.keymap.set("leader", "n c", "terminal.to_compile")
        ned.keymap.set("leader", "x", "modal.normal_toggle")
        ned.keymap.set("search", "M-a", "isearch.export")
    "#;
    let opts = UnitOptions {
        startup: false,
        class: OwnerClass::User,
        ..UnitOptions::startup()
    };
    let report = unit::run_source(h.core(), "copy keys", source, &opts);
    assert!(report.ok(), "{:?}", report.lines());
}

pub(crate) fn posix_env() -> Vec<(OsString, Option<OsString>)> {
    ned_platform::test_tools::posix_env()
        .into_iter()
        .map(|(name, value)| (name, Some(value)))
        .collect()
}

pub(crate) fn spec(h: &Harness, name: &str, script: &str) -> TermSpec {
    TermSpec {
        name: Arc::from(name),
        kind: TermKind::Command,
        argv: ned_platform::test_tools::posix_argv(&["/bin/sh", "-c", script]),
        cwd: h.fixture().dir().to_path_buf(),
        env: posix_env(),
        placement: Placement::Popup,
        state: TermState::Char,
        follow: false,
    }
}

pub(crate) fn open(h: &mut Harness, name: &str, script: &str) -> BufferId {
    let spec = spec(h, name, script);
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a terminal");
    h.settle();
    b
}

pub(crate) fn name_of(h: &mut Harness, b: BufferId) -> String {
    h.update(|cx| cx.editor().buffers.get(b).expect("the buffer").name().to_string())
}

pub(crate) fn wait_screen(h: &mut Harness, b: BufferId, text: &str) -> bool {
    let args = vec![
        Value::Str(Arc::from(name_of(h, b))),
        Value::Str(Arc::from(text)),
        Value::Int(i64::try_from(LIMIT.as_millis()).expect("ms")),
    ];
    ext::term::call(h, "wait_screen", args).expect("a wait") == Value::Bool(true)
}

pub(crate) fn state(h: &mut Harness, b: BufferId) -> Option<TermState> {
    h.update(|cx| manager::state(cx.editor(), b))
}

/// Point's line and column (characters) in the terminal's window.
pub(crate) fn point(h: &mut Harness, b: BufferId) -> (u32, u32) {
    h.update(|cx| {
        let ed = cx.editor();
        ed.flush(b);
        let view = ed.view_showing(b).expect("a window");
        let head = ed.views.get(view).expect("the window").sels.primary().head;
        ed.buffers
            .get(b)
            .expect("the buffer")
            .text()
            .to_line_col(head, ColumnUnit::Char)
    })
}

pub(crate) fn newest_kill(h: &mut Harness) -> Option<String> {
    h.update(|cx| cx.editor().kill.current().map(|k| k.joined().to_string()))
}

pub(crate) fn clipboard(h: &mut Harness) -> Option<String> {
    match ext::call(h, "clip", "clipboard", Vec::new()).expect("the clipboard") {
        Value::Str(text) => Some(text.to_string()),
        _ => None,
    }
}
