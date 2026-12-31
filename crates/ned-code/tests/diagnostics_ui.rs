// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_app::headless::{Harness, HarnessOpts};
use ned_core::value::Value;
use ned_display::{Style, UnderlineKind, ViewContent};
use ned_lua::Vm;
use ned_text::{DecorFilter, DecorKind};

const TEXT: &str = "fn main() {\n    let x = 1;\n    let y = z;\n}\n";

fn harness() -> Harness {
    open("src/main.rs", TEXT)
}

fn open(path: &str, text: &str) -> Harness {
    let mut h = Harness::new(HarnessOpts {
        files: vec![(path.to_owned(), text.to_owned())],
        ..HarnessOpts::default()
    })
    .expect("a harness");
    h.keys("C-x C-f");
    h.type_text(path);
    h.keys("RET");
    h.settle();
    lua(&mut h, "ned.option.set('lsp.diagnostics', true)");
    h
}

fn lua(h: &mut Harness, source: &str) -> Value {
    let source = source.to_owned();
    h.run("diagnostics.lua", move |core| async move {
        let vm = Vm::of(&core).expect("the editor has a VM");
        vm.eval(&core, "diagnostics.lua", &source)
    })
    .expect("the evaluation ran")
    .unwrap_or_else(|err| panic!("{err}"))
}

/// The starts of `main.rs`'s diagnostics in the store and of their underlines.
fn marked(h: &mut Harness) -> (Vec<usize>, Vec<usize>) {
    h.settle();
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("main.rs").expect("the file's buffer");
        let snapshot = ed.diagnostics.snapshot();
        let stored = snapshot.of(b).iter().map(|d| d.range.start).collect();
        let buffer = ed.buffers.get(b).expect("the buffer");
        let waves = ed
            .ext
            .get::<ned_core::diagnostics::Underlines>()
            .expect("diagnostic faces");
        let drawn = buffer
            .decor()
            .query(0..buffer.text().len(), &DecorFilter::default())
            .filter(|(_, _, d)| matches!(d.kind, DecorKind::Highlight { face } if waves.0.contains(&face)))
            .map(|(range, _, _)| range.start)
            .collect();
        (stored, drawn)
    })
}

fn style(h: &Harness, at: u32) -> Style {
    let snap = h.snapshot();
    let view = snap.frames[0].views.iter().find(|v| v.selected).expect("window");
    let ViewContent::Text(text) = &view.content else {
        panic!("a text view")
    };
    let run = text.rows[0]
        .runs
        .iter()
        .find(|r| (r.text.0..r.text.1).contains(&at))
        .expect("run");
    *snap.styles.get(run.style)
}

#[test]
fn a_diagnostic_wave_replaces_a_markdown_link_underline_only_in_its_range() {
    let mut h = open("link.md", "[link](target)\n");
    let link = style(&h, 1);
    assert!(matches!(link.underline, Some((UnderlineKind::Line, _))));
    lua(
        &mut h,
        r#"ned.lsp.diagnostics.set(ned.buffer.current(), "test", {
            { start = 2, ["end"] = 4, severity = "error", message = "broken" },
        })"#,
    );
    h.settle();
    let marked = style(&h, 2);
    assert_eq!(marked.fg, link.fg);
    assert!(matches!(marked.underline, Some((UnderlineKind::Wave, _))));
    assert_eq!(style(&h, 1), link);
    assert_eq!(style(&h, 4), link);
}

#[test]
fn diagnostic_waves_keep_syntax_and_both_tags() {
    use ned_core::diagnostics::{DiagSource, DiagTags, Diagnostic, Severity, map};
    use ned_core::face::single;

    let mut h = harness();
    let original = style(&h, 0).fg;
    let (error, dim) = h.update(|cx| {
        let b = cx.editor().buffers.by_name("main.rs").expect("buffer");
        let mut old = Diagnostic::new(0..7, Severity::Error, "deprecated", "test");
        old.tags = DiagTags::DEPRECATED;
        let mut unused = Diagnostic::new(3..7, Severity::Warning, "unused", "test");
        unused.tags = DiagTags::UNNECESSARY;
        let source = DiagSource::Checker("test".into());
        assert!(map::publish(cx, b, source, None, vec![old, unused]));
        let faces = &cx.editor().reg.faces;
        let id = |name| single(faces.id(name).expect("diagnostic face"));
        (id("diagnostic-error"), id("diagnostic-unnecessary"))
    });
    h.settle();
    let (keyword, name) = (style(&h, 0), style(&h, 3));
    assert_eq!(keyword.fg, original);
    assert_eq!(name.fg, h.snapshot().styles.get(dim).fg);
    assert!(keyword.strike.is_some() && name.strike.is_some());
    assert!(keyword.underline.is_some());
    assert_eq!(name.underline, h.snapshot().styles.get(error).underline);
}

#[test]
fn inline_diagnostics_follow_focus_without_cursor_motion() {
    let mut h = harness();
    lua(
        &mut h,
        r#"
        ned.opt.lsp.diagnostics_inline = true
        ned.opt.lsp.diagnostics_inline_position = "below"
        local first = ned.view.current()
        _G.second = first:split("below")
        local at = first.buffer:pos { line = 2, col = 4 }
        second:set_selections({ at })
        ned.lsp.diagnostics.set(first.buffer, "test", {
            { start = 0, severity = "warning", message = "warning" },
            { start = at, severity = "info", message = "info" },
        })"#,
    );
    let expanded = r#"
        local b = ned.buffer.current()
        for _, d in ipairs(ned.decor.namespace("diagnostics-inline"):get(b)) do
            if d.kind == "virtual_lines" then return b:line_col(d.from).line end
        end"#;
    h.settle();
    assert_eq!(lua(&mut h, expanded), Value::Int(1));
    lua(&mut h, "second:select()");
    h.settle();
    assert_eq!(lua(&mut h, expanded), Value::Int(2));
}

fn run(h: &mut Harness, command: &str) {
    lua(
        h,
        &format!("ned.spawn(function() ned.command.run('{command}') end)"),
    );
    h.settle();
}

#[test]
fn an_explicit_check_explains_why_an_untitled_buffer_was_not_checked() {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    h.keys("M-x file.new RET").settle();
    h.keys("M-x lsp.diagnostics_check RET").settle();
    assert_eq!(h.echo().as_deref(), Some("lsp.diagnostics is off"));
    lua(&mut h, "ned.option.set('lsp.diagnostics', true)");
    h.keys("M-x lsp.diagnostics_check RET").settle();
    assert_eq!(
        h.echo().as_deref(),
        Some("No language server or checker serves this buffer")
    );
}

#[test]
fn an_explicit_check_reaches_a_lua_only_checker_in_its_buffer() {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    h.keys("M-x file.new RET").settle();
    lua(
        &mut h,
        r#"
        ned.option.set("lsp.diagnostics", true)
        ned.on("diagnostics.check_requested", function(ev)
            ned.lsp.diagnostics.set(ev.buffer, "mine", { { start = 0, message = "checked" } })
        end, { buffer = ned.buffer.current(), once = true })
        ned.on("diagnostics.check_requested", function() error("wrong mode") end, { mode = "rust" })
        "#,
    );
    h.keys("M-x lsp.diagnostics_check RET").settle();
    assert_eq!(
        lua(
            &mut h,
            "return ned.lsp.diagnostics.get(ned.buffer.current())[1].message"
        ),
        Value::Str("checked".into())
    );
    assert_ne!(
        h.echo().as_deref(),
        Some("No language server or checker serves this buffer")
    );
    h.keys("M-x lsp.diagnostics_check RET").settle();
    assert_eq!(
        h.echo().as_deref(),
        Some("No language server or checker serves this buffer")
    );
}

#[test]
fn diagnostics_a_command_sets_move_with_its_later_edits_only() {
    let mut h = harness();
    lua(
        &mut h,
        r#"
        local function mark(buf, at)
            ned.lsp.diagnostics.set(buf, "mine", { { start = at, ["end"] = at + 1, message = "here" } })
        end
        ned.command.define("test.edit_then_mark", { doc = "Edits, then marks.", run = function()
            local buf = ned.buffer.current()
            buf:insert(0, "ab")
            mark(buf, 3)
        end })
        ned.command.define("test.mark_then_edit", { doc = "Marks, then edits.", run = function()
            local buf = ned.buffer.current()
            mark(buf, 3)
            buf:insert(0, "ab")
            _G.within = ned.lsp.diagnostics.get(buf)[1].start
        end })
        ned.command.define("test.mark_between_edits", { doc = "Marks between edits.", run = function()
            local buf = ned.buffer.current()
            buf:insert(0, "ab")
            mark(buf, 3)
            buf:insert(0, "cdef")
            _G.within = ned.lsp.diagnostics.get(buf)[1].start
        end })
        ned.command.define("test.mark_in_failed_transaction", { doc = "Rolls edits back.", run = function()
            local buf = ned.buffer.current()
            pcall(buf.transaction, buf, function()
                buf:insert(0, "ab")
                mark(buf, 5)
                error("undone")
            end)
        end })"#,
    );
    run(&mut h, "test.edit_then_mark");
    assert_eq!(marked(&mut h), (vec![3], vec![3]));

    run(&mut h, "test.mark_then_edit");
    assert_eq!(marked(&mut h), (vec![5], vec![5]));
    assert_eq!(lua(&mut h, "return _G.within"), Value::Int(5));

    run(&mut h, "test.mark_between_edits");
    assert_eq!(marked(&mut h), (vec![7], vec![7]));
    assert_eq!(lua(&mut h, "return _G.within"), Value::Int(7));

    run(&mut h, "test.mark_in_failed_transaction");
    assert_eq!(
        marked(&mut h),
        (vec![3], vec![3]),
        "the undone insertion moves it back"
    );

    lua(&mut h, "ned.buffer.current():insert(0, 'x')");
    assert_eq!(
        marked(&mut h),
        (vec![4], vec![4]),
        "a later command's edit moves it once"
    );
}

/// Reversing a deletion cannot recover diagnostic positions inside the deleted text.
#[test]
fn diagnostics_keep_their_places_when_a_deletion_over_them_is_undone() {
    let mut h = harness();
    lua(
        &mut h,
        r#"
        local function mark(buf, source, at)
            ned.lsp.diagnostics.set(buf, source, { { start = at, ["end"] = at + 1, message = source } })
        end
        local function fail(buf, edits)
            pcall(buf.transaction, buf, function()
                edits()
                error("undone")
            end)
        end
        ned.command.define("test.fail_whole", { doc = "Rolls a transaction back.", run = function()
            local buf = ned.buffer.current()
            mark(buf, "mine", 3)
            fail(buf, function() buf:delete(0, 5) end)
            _G.within = ned.lsp.diagnostics.get(buf)[1].start
        end })
        ned.command.define("test.fail_joined", { doc = "Rewinds to a checkpoint.", run = function()
            local buf = ned.buffer.current()
            mark(buf, "mine", 3)
            buf:insert(0, "ab")
            fail(buf, function()
                buf:insert(0, "cd")
                buf:replace(0, 9, "x")
            end)
        end })
        ned.command.define("test.fail_publishing", { doc = "Publishes, then fails.", run = function()
            local buf = ned.buffer.current()
            mark(buf, "mine", 3)
            mark(buf, "other", 8)
            fail(buf, function()
                buf:delete(0, 5)
                mark(buf, "mine", 6)
            end)
        end })"#,
    );
    run(&mut h, "test.fail_whole");
    assert_eq!(marked(&mut h), (vec![3], vec![3]));
    assert_eq!(lua(&mut h, "return _G.within"), Value::Int(3));

    run(&mut h, "test.fail_joined");
    assert_eq!(
        marked(&mut h),
        (vec![5], vec![5]),
        "the edit before the failed part stays"
    );

    run(&mut h, "test.fail_publishing");
    assert_eq!(
        marked(&mut h),
        (vec![8, 11], vec![8, 11]),
        "a set published in the failed part moves back with the text; the other is where it was"
    );
}
