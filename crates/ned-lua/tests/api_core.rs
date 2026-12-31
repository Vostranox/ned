// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::sync::{Arc, Mutex};

use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{BufferId, Version, ViewId};
use ned_core::AsyncCx;
use ned_core::buffer::ExternalText;
use ned_core::value::{ScriptError, Value};
use ned_lua::{UnitOptions, Vm, unit};
use ned_text::{PreparedChange, Text};

fn harness() -> Harness {
    Harness::new(HarnessOpts::default()).expect("the harness starts")
}

fn config(h: &Harness, source: &str) {
    let report = unit::run_source(h.core(), "init.lua", source.as_bytes(), &UnitOptions::startup());
    assert!(report.ok(), "{:?}", report.lines());
}

fn eval(h: &mut Harness, code: &str) -> Result<Value, ScriptError> {
    let code = code.to_owned();
    h.run("eval", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "t.lua", &code)
    })
    .expect("the evaluation ends")
}

fn text(h: &mut Harness, code: &str) -> String {
    match eval(h, code) {
        Ok(Value::Str(s)) => s.to_string(),
        other => panic!("{code}: expected a string, got {other:?}"),
    }
}

fn focused(core: &AsyncCx) -> (ViewId, BufferId) {
    core.read(|r| {
        let ed = r.editor();
        let view = ed
            .focused_view(ed.focused_frame().expect("a frame"))
            .expect("a view");
        (view, ed.views[view].buffer)
    })
    .expect("the editor is free")
}

fn nodes(core: &AsyncCx, b: BufferId) -> usize {
    core.read(|r| {
        r.editor()
            .buffers
            .get(b)
            .map_or(0, |buffer| buffer.history().node_count())
    })
    .expect("the editor is free")
}

fn last_command(core: &AsyncCx) -> Option<String> {
    core.read(|r| {
        let ed = r.editor();
        ed.cmdloop
            .outside
            .last_command
            .and_then(|c| ed.reg.commands.get(c))
            .map(|d| d.name.to_string())
    })
    .expect("the editor is free")
}

const CURSORS: &str = r#"
    ned.command.define("test.cursors", {
      doc = "Fill the buffer and put a cursor before every a.",
      run = function(cx)
        cx.buffer:insert(string.rep("ab", 1000))
        local heads = {}
        for i = 1, 1000 do heads[i] = (i - 1) * 2 end
        cx.view:set_selections(heads)
      end,
    })
    ned.keymap.set("global", "<f5>", "test.cursors")
"#;

fn heads(h: &mut Harness) -> String {
    text(
        h,
        "local s = {} for _, x in ipairs(ned.view.current():selections()) do s[#s + 1] = x.head end \
         return table.concat(s, ',')",
    )
}

#[test]
fn buffer_edits_in_an_each_body_go_through_its_selection() {
    let mut h = harness();
    config(
        &h,
        r#"
        ned.command.define("test.three", {
          doc = "Put cursors on a, b and c.",
          run = function(cx)
            cx.buffer:delete(0, cx.buffer:len())
            cx.buffer:insert(0, "a-b-c")
            cx.view:set_selections({ 0, 2, 4 })
          end,
        })
        ned.command.define("test.at_point", {
          doc = "Insert at point, at each cursor.",
          each = function(cx) cx.buffer:insert("Z") end,
        })
        ned.command.define("test.at_head", {
          doc = "Insert at the head through the buffer, then through the selection.",
          each = function(cx, sel) cx.buffer:insert(sel.head, "XX") sel:insert("YY") end,
        })
        ned.command.define("test.cut", {
          doc = "Delete the character at each cursor through the buffer.",
          each = function(cx, sel) cx.buffer:delete(sel.head, sel.head + 1) end,
        })
        ned.keymap.set("global", "<f5>", "test.three")
        ned.keymap.set("global", "<f6>", "test.at_point")
        ned.keymap.set("global", "<f7>", "test.at_head")
        ned.keymap.set("global", "<f8>", "test.cut")
    "#,
    );
    h.keys("<f5>");
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "Za-Zb-Zc", "point is the visited cursor");
    assert_eq!(
        heads(&mut h),
        "1,4,7",
        "each cursor moved after its own insertion"
    );
    h.keys("<f5>");
    h.keys("<f7>");
    assert_eq!(h.buffer("scratch"), "YYXXa-YYXXb-YYXXc");
    assert_eq!(heads(&mut h), "2,8,14", "the other cursors followed every edit");
    h.keys("<f5>");
    h.keys("<f8>");
    assert_eq!(h.buffer("scratch"), "--");
    assert_eq!(heads(&mut h), "0,1,2");
}

#[test]
fn a_caught_transaction_restores_the_visited_cursor_and_its_edits() {
    let mut h = harness();
    config(
        &h,
        r#"
        local b = ned.buffer.current()
        b:insert(0, "abc")
        ned.view.current():set_selections({ 0, 2 })
        ned.command.define("test.retry", {
          doc = "Insert at each cursor after a failed edit.",
          each = function(cx, sel)
            assert(not pcall(cx.buffer.transaction, cx.buffer, function(t)
              t:insert("x")
              error("stop")
            end))
            sel:insert("!")
          end,
        })
        ned.keymap.set("global", "<f6>", "test.retry")
    "#,
    );
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "!ab!c");
    assert_eq!(heads(&mut h), "1,4");
}

#[test]
fn a_failing_each_body_takes_back_only_its_own_edits() {
    let mut h = harness();
    config(&h, CURSORS);
    config(
        &h,
        r#"
        ned.command.define("test.fail_late", {
          doc = "Fail at the first selection, after the others edited.",
          each = function(cx, sel)
            if sel.index == 1 then sel:insert("X") error("the first one fails") end
            sel:insert("!")
          end,
        })
        ned.keymap.set("global", "<f6>", "test.fail_late")
    "#,
    );
    h.keys("<f5>");
    h.keys("<f6>");
    assert_eq!(
        h.buffer("scratch"),
        format!("ab{}", "!ab".repeat(999)),
        "the other bodies' edits stay"
    );
}

#[test]
fn an_each_body_cannot_yield_and_its_selection_dies_with_it() {
    let mut h = harness();
    config(
        &h,
        r#"
        ned.command.define("test.sleepy", {
          doc = "Sleep at each cursor.",
          each = function(cx, sel) kept = sel; ned.sleep(5) end,
        })
        ned.keymap.set("global", "<f6>", "test.sleepy")
    "#,
    );
    h.keys("<f6>");
    let echo = h.echo().unwrap_or_default();
    assert!(echo.contains("async call inside transaction"), "{echo}");
    assert_eq!(
        text(
            &mut h,
            "local ok, e = pcall(function() return kept.head end) return e.kind"
        ),
        "not_found",
        "a selection kept past its body raises not_found"
    );
}

#[test]
fn a_nested_run_joins_the_outer_undo_node_and_the_outer_command_is_last() {
    let mut h = harness();
    config(
        &h,
        r#"
        ned.command.define("test.inner", {
          doc = "Insert inner.",
          run = function(cx) cx.buffer:insert("inner") end,
        })
        ned.command.define("test.outer", {
          doc = "Insert outer and run test.inner.",
          run = function(cx) cx.buffer:insert("outer "); ned.command.run("test.inner"); cx.buffer:insert(" again") end,
        })
        ned.keymap.set("global", "<f6>", "test.outer")
    "#,
    );
    let (_, b) = focused(h.core());
    let before = nodes(h.core(), b);
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "outer inner again");
    assert_eq!(nodes(h.core(), b), before + 1);
    assert_eq!(last_command(h.core()).as_deref(), Some("test.outer"));
}

#[test]
fn a_failed_inner_transaction_puts_point_back_before_the_next_insert() {
    let mut h = harness();
    let after = text(
        &mut h,
        r#"
        local b = ned.buffer.current()
        b:insert(0, "abcde")
        ned.view.current():set_selections({ 2 })
        b:transaction(function(t)
          t:insert(0, ">")
          assert(not pcall(t.transaction, t, function(inner)
            inner:delete(0, 5)
            error("stop")
          end))
          t:insert("!")
        end)
        return b:text()
    "#,
    );
    assert_eq!(after, ">ab!cde");
}

#[test]
fn a_refusal_before_the_first_edit_restores_point() {
    let mut h = harness();
    let after = text(
        &mut h,
        r#"
        local b, v = ned.buffer.current(), ned.view.current()
        b:insert(0, "abcde")
        v:set_selections({2})
        b:transaction(function(t)
          assert(not pcall(t.transaction, t, function(inner)
            v:set_selections({0})
            inner:undo()
          end))
          t:insert("!")
        end)
        return b:text()
    "#,
    );
    assert_eq!(after, "ab!cde");
}

#[test]
fn a_nested_rollback_follows_point_into_and_out_of_a_hidden_buffer() {
    let mut h = harness();
    let after = text(
        &mut h,
        r#"
        local b, v = ned.buffer.current(), ned.view.current()
        local other = ned.buffer.create{ name = "other" }
        b:insert(0, "abcde")
        v:set_selections({2})
        b:transaction(function(t)
          for _, next_buffer in ipairs({other, b}) do
            assert(not pcall(t.transaction, t, function(inner)
              inner:delete(0, 4)
              v:set_buffer(next_buffer)
              error("stop")
            end))
            assert(v.buffer == next_buffer)
          end
          t:insert("!")
        end)
        return b:text()
    "#,
    );
    assert_eq!(after, "ab!cde");
}

#[test]
fn history_cannot_commit_an_open_or_joined_section() {
    let mut h = harness();
    config(
        &h,
        r#"
        ned.command.define("test.history", {
          doc = "Try redo and undo inside buffer edits.",
          run = function(cx)
            local b = cx.buffer
            assert(not pcall(b.transaction, b, function(t) t:insert(0, "X") t:redo() end))
            assert(b:len() == 0)
            b:insert(0, "ok")
            assert(not pcall(b.with_writable, b, function(t) t:insert(0, "Y") t:undo() end))
            b:insert(2, "!")
          end,
        })
        ned.keymap.set("global", "<f6>", "test.history")
    "#,
    );
    h.keys("<f6>");
    assert_eq!(h.buffer("scratch"), "ok!");
    assert_eq!(
        text(&mut h, "local b = ned.buffer.current() b:undo() return b:text()"),
        ""
    );
}

#[test]
fn a_writable_section_that_unwinds_leaves_its_buffer_read_only() {
    let mut h = harness();
    h.run("bug", |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        let lua = vm.lua();
        let bug = lua
            .create_function(|_, ()| -> mlua::Result<()> { panic!("a bug in Rust code Lua called") })
            .expect("a function");
        lua.globals().set("rust_bug", bug).expect("a global");
    })
    .expect("the function is installed");
    config(
        &h,
        r#"
        ned.buffer.create{ name = "ro", text = "text", read_only = true }
        ned.command.define("test.unwind", {
          doc = "Hit a Rust panic inside a writable section.",
          run = function()
            ned.buffer.get("ro"):with_writable(function(b) b:insert(0, "in ") rust_bug() end)
          end,
        })
        ned.command.define("test.nested", {
          doc = "Run a transaction inside a writable section, then edit.",
          run = function()
            ned.buffer.get("ro"):with_writable(function(b) b:transaction(function() end) b:insert(0, "yes ") end)
          end,
        })
        ned.keymap.set("global", "<f5>", "test.unwind")
        ned.keymap.set("global", "<f6>", "test.nested")
    "#,
    );
    h.keys("<f5>");
    assert_eq!(h.buffer("ro"), "text", "the failed command's edit is undone");
    assert_eq!(
        text(
            &mut h,
            "local ro = ned.buffer.get('ro') local ok, e = pcall(ro.insert, ro, 0, 'leak ') return e.kind"
        ),
        "read_only",
        "the unwound section left the buffer read-only"
    );
    h.keys("<f6>");
    assert_eq!(
        h.buffer("ro"),
        "yes text",
        "a nested transaction does not end the writable section around it"
    );
}

#[test]
fn a_failed_unit_takes_its_commands_and_providers_back() {
    let h = harness();
    let hooks = || {
        h.core()
            .read(|r| r.editor().reg.subscriptions.len())
            .expect("the editor is free")
    };
    let before = hooks();
    let report = unit::run_source(
        h.core(),
        "broken.lua",
        br#"
        ned.command.define("test.broken", { doc = "Never stays.", run = function() end })
        ned.decor.provider{ namespace = ned.decor.namespace("test.lazy"), on_visible = function() end }
        error("the unit fails")
        "#,
        &UnitOptions::startup(),
    );
    assert!(!report.ok());
    assert_eq!((report.rolled_back.commands, report.rolled_back.hooks), (1, 1));
    let placeholder = h
        .core()
        .read(|r| {
            let commands = &r.editor().reg.commands;
            let def = commands.get(commands.id("test.broken")?)?;
            Some(def.flags.contains(ned_core::command::CmdFlags::PLACEHOLDER))
        })
        .expect("the editor is free");
    assert_eq!(placeholder, Some(true), "the command is a placeholder again");
    assert_eq!(hooks(), before, "the provider's subscription went");
}

struct Source(Mutex<String>);

impl ExternalText for Source {
    fn content_seq(&self) -> u64 {
        1
    }

    fn materialize(
        &self,
        base: &Text,
        at: Version,
        _rows: Option<std::ops::Range<u32>>,
        _cancel: &ned_base::CancelToken,
    ) -> PreparedChange {
        let text = self.0.lock().expect("the source's lock").clone();
        PreparedChange::from_text(base, at, Text::from(text.as_str()))
    }
}

#[test]
fn fresh_text_materializes_an_external_source_first() {
    let mut h = harness();
    config(
        &h,
        r#"
        ext = ned.buffer.create{ name = "external", text = "old", read_only = true }
        ned.command.define("test.fresh", {
          doc = "Read the external buffer's text, then its fresh text.",
          run = function() stale = ext:text(); fresh = ext:text_fresh() end,
        })
        ned.keymap.set("global", "<f6>", "test.fresh")
    "#,
    );
    let b = h
        .core()
        .read(|r| r.editor().buffers.by_name("external"))
        .expect("the editor is free")
        .expect("the buffer exists");
    h.update(move |cx| {
        let source: Arc<dyn ExternalText> = Arc::new(Source(Mutex::new("new text".to_owned())));
        cx.editor()
            .buffers
            .get_mut(b)
            .expect("the buffer exists")
            .ext
            .insert(source);
    });
    h.keys("<f6>");
    assert_eq!(text(&mut h, "return stale"), "old");
    assert_eq!(text(&mut h, "return fresh"), "new text");
    assert_eq!(h.buffer("external"), "new text", "the materialized text stays");
}
