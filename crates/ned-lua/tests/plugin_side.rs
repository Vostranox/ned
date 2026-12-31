// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{FrameId, InputSeq, Version, ViewId};
use ned_core::view::pointer::{Hit, HitArea, HitTarget, InputEvent, Mods, MouseButton, PointerKind};
use ned_core::view::side::{self, Side};
use ned_lua::{UnitOptions, unit};

const PLUGIN: &str = r#"
ned.list.define("tree-panel", {
  visit = function(buf, item, how) ned.message("visit %s %s", item.data.path, how) end,
  click = function(buf, item, ev)
    if item.data.dir and ev.button == "left" and ev.clicks == 1 then
      ned.message("toggle %s", item.data.path)
      return true
    end
    return false
  end,
})
ned.command.define("tree.open", {
  doc = "Open the tree panel.",
  run = function()
    local buf = ned.list.create { name = "tree", mode = "tree-panel", text = "src/\n  main.rs\nREADME.md\n" }
    ned.list.items(buf):set {
      { line = 1, kind = "entry", data = { path = "src", dir = true } },
      { line = 2, kind = "entry", data = { path = "src/main.rs" } },
      { line = 3, kind = "entry", data = { path = "README.md" } },
    }
    ned.display_buffer(buf, "side", { side = "left", width = 24, no_other_window = true })
  end,
})
"#;

fn with_panel() -> (Harness, ViewId) {
    let mut h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    let report = h
        .run("plugin", |core| async move {
            unit::run_source(&core, "plugin.lua", PLUGIN.as_bytes(), &UnitOptions::evaluation())
        })
        .expect("the plugin ran");
    assert!(report.ok(), "{:?}", report.lines());
    h.keys("M-x tree.open RET");
    let panel = h
        .update(|cx| side::window_on(cx.editor(), Side::Left))
        .expect("the panel is open");
    (h, panel)
}

fn frame(h: &mut Harness) -> FrameId {
    h.update(|cx| cx.editor().focused_frame()).expect("a frame")
}

fn send(h: &mut Harness, frame: FrameId, view: ViewId, kind: PointerKind, p: usize, at: (f32, f32)) {
    let ev = pointer(frame, view, kind, p, at);
    h.run("pointer", move |core| async move {
        core.update(|cx| {
            let sink = cx.editor().reg.hooks.dispatch.pointer.clone().expect("the sink");
            sink.pointer(cx, &ev);
        })
        .expect("free");
    });
}

fn pointer(frame: FrameId, view: ViewId, kind: PointerKind, p: usize, (x, y): (f32, f32)) -> InputEvent {
    InputEvent::Pointer {
        seq: InputSeq(1),
        frame,
        kind,
        hit: Some(Hit {
            view: Some(view),
            float: None,
            area: HitArea::Body,
            row: 0,
            target: HitTarget::Pos(p),
            buffer: None,
            version: Version::ZERO,
            inline: false,
            void: false,
        }),
        pos: (x, y),
        mods: Mods::empty(),
    }
}

fn press(button: MouseButton, clicks: u8) -> PointerKind {
    PointerKind::Press { button, clicks }
}

#[test]
fn clicks_on_the_panel_reach_the_plugin_and_else_visit() {
    let (mut h, panel) = with_panel();
    let f = frame(&mut h);
    let at = (40.0, 10.0);
    send(&mut h, f, panel, press(MouseButton::Left, 1), 1, at);
    assert_eq!(
        h.echo().as_deref(),
        Some("toggle src"),
        "the plugin's click took the directory"
    );
    send(&mut h, f, panel, press(MouseButton::Left, 1), 8, at);
    let point = h.update(|cx| cx.editor().views[panel].sels.primary().head);
    assert_eq!(
        point, 8,
        "mouse-1 puts point where it clicks, not on the file's item"
    );
    send(&mut h, f, panel, press(MouseButton::Left, 2), 8, at);
    assert_eq!(
        h.echo().as_deref(),
        Some("visit src/main.rs here"),
        "a double click visits"
    );
    send(&mut h, f, panel, press(MouseButton::Middle, 1), 16, at);
    assert_eq!(
        h.echo().as_deref(),
        Some("visit README.md other"),
        "mouse-2 visits in another window"
    );
}
