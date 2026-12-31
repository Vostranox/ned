// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test stops at its first broken expectation"
)]

use std::fmt::Write as _;
use std::fs;

use fixture::terminal;
use golden::{bless, repo_path};
use ned_vt::{
    Effects, ProgressState, PromptKind, PromptMark, PromptRow, ScreenPoint, TermSize, TerminalBackend,
    VtTerminal, parse_cwd,
};

#[path = "support/fixture.rs"]
mod fixture;
#[path = "support/golden.rs"]
mod golden;

fn check_golden(name: &str, actual: &str) {
    check_golden_in("tests/data/vt/osc", name, actual);
}

fn check_golden_in(dir: &str, name: &str, actual: &str) {
    let path = repo_path(&format!("{dir}/{name}.golden"));
    if bless() {
        fs::write(&path, actual).unwrap();
        return;
    }
    let expected =
        fs::read_to_string(&path).unwrap_or_else(|_| panic!("{} (bless with NED_BLESS=1)", path.display()));
    assert_eq!(expected, actual, "{} changed", path.display());
}

fn letter(kind: PromptKind) -> char {
    match kind {
        PromptKind::PromptStart => 'A',
        PromptKind::CommandStart => 'B',
        PromptKind::OutputStart => 'C',
        PromptKind::CommandEnd { .. } => 'D',
    }
}

fn exit_of(kind: PromptKind) -> Option<i32> {
    match kind {
        PromptKind::CommandEnd { exit } => exit,
        _ => None,
    }
}

fn field<'a>(text: &'a str, after: &str, until: char) -> &'a str {
    let start = text.find(after).map_or(text.len(), |i| i + after.len());
    let rest = &text[start..];
    &rest[..rest.find(until).unwrap_or(rest.len())]
}

/// `(kind, row, col, exit)` of every mark in the summary's `primary events` line.
fn recorded_marks(summary: &str) -> Vec<(char, u32, u16, Option<i32>)> {
    let events = summary
        .lines()
        .find(|l| l.starts_with("primary events:"))
        .unwrap();
    events
        .split("PromptMark { ")
        .skip(1)
        .map(|mark| {
            let kind = field(mark, "kind: '", '\'').chars().next().unwrap();
            let row = field(mark, "row: ", ',').parse().unwrap();
            let col = field(mark, "col: ", ',').parse().unwrap();
            let exit = field(mark, "exit: ", ' ');
            let exit = exit
                .strip_prefix("Some(")
                .map(|n| n.trim_end_matches(')').parse().unwrap());
            (kind, row, col, exit)
        })
        .collect()
}

fn recorded_rows(summary: &str) -> Vec<(u32, u8)> {
    let rows = summary
        .lines()
        .find(|l| l.starts_with("primary semantic rows:"))
        .unwrap();
    rows.split("), (")
        .map(|entry| {
            let entry = entry.trim_start_matches("primary semantic rows: [(");
            let row = entry[..entry.find(',').unwrap()].parse().unwrap();
            let role = field(entry, "row-prompt=", ' ').parse().unwrap();
            (row, role)
        })
        .collect()
}

fn role(row: PromptRow) -> u8 {
    match row {
        PromptRow::None => 0,
        PromptRow::Prompt => 1,
        PromptRow::Continuation => 2,
    }
}

#[test]
fn fish_marks_rows_and_directories_match_the_recording() {
    let out = repo_path("tests/data/oracles/term/out");
    let stream = fs::read(out.join("fish133.raw")).unwrap();
    let summary = fs::read_to_string(out.join("fish133.summary")).unwrap();
    let mut t = terminal(90, 20);
    let mut marks: Vec<PromptMark> = Vec::new();
    let mut cwds = Vec::new();
    let mut titles = Vec::new();
    // Small feeds, so each title is seen (a feed keeps the last title).
    for chunk in stream.chunks(64) {
        let mut effects = Effects::default();
        t.feed(chunk, &mut effects);
        marks.extend(effects.prompts);
        cwds.extend(effects.cwds.iter().filter_map(|raw| parse_cwd(raw, "pc")));
        titles.extend(effects.title);
    }
    let commands = t.command_blocks(0..20);
    assert_eq!(
        commands
            .iter()
            .map(|b| b.command.finished.unwrap().1)
            .collect::<Vec<_>>(),
        [Some(0), Some(1), Some(0), Some(0)],
        "fish completes each command"
    );
    assert_eq!(commands[1].command.line.as_deref(), Some("false"));
    let ours: Vec<_> = marks
        .iter()
        .map(|m| {
            let at = m.at.expect("fish marks its prompts on the primary screen");
            (letter(m.kind), at.row, at.col, exit_of(m.kind))
        })
        .collect();
    assert_eq!(
        ours,
        recorded_marks(&summary),
        "the marks `fish133.summary` records"
    );
    let rows: Vec<_> = (0..20)
        .map(|row| {
            (
                row,
                role(
                    t.row_facts(row)
                        .unwrap_or_else(|err| panic!("row {row}: {err}"))
                        .prompt,
                ),
            )
        })
        .filter(|(_, role)| *role != 0)
        .collect();
    assert_eq!(rows, recorded_rows(&summary), "libghostty's semantic rows");
    assert_eq!(
        cwds.last().map(|p| p.display().to_string()).as_deref(),
        Some("/tmp")
    );
    assert_eq!(titles.last().map(String::as_str), Some("/tmp"));
    assert!(t.cursor_at_prompt(), "fish waits at its fifth prompt");

    let mut golden = String::new();
    for (kind, row, col, exit) in &ours {
        writeln!(golden, "mark {kind} {row},{col} exit={exit:?}").unwrap();
    }
    for (row, role) in &rows {
        writeln!(golden, "row {row} prompt={role}").unwrap();
    }
    for cwd in &cwds {
        writeln!(golden, "cwd {}", cwd.display()).unwrap();
    }
    for title in &titles {
        writeln!(golden, "title {title}").unwrap();
    }
    check_golden("fish133", &golden);
}

fn session() -> Vec<u8> {
    let mut stream = Vec::new();
    for n in 0..5 {
        let args = "x".repeat(60 + n * 7);
        let block = format!(
            "\x1b]133;A\x07λ ❯ \x1b]133;B\x07echo {n} {args}\r\n\x1b]133;C\x07output {n}\r\n\x1b]133;D;{n}\x07"
        );
        stream.extend_from_slice(block.as_bytes());
    }
    stream.extend_from_slice("\x1b]133;A\x07λ ❯ ".as_bytes());
    stream
}

fn prompt_rows(t: &VtTerminal) -> Vec<u32> {
    let total = u32::try_from(t.scrollbar().total).unwrap();
    (0..total)
        .filter(|&row| {
            let facts = t.row_facts(row).unwrap();
            facts.prompt == PromptRow::Prompt && !facts.wrap_continuation
        })
        .collect()
}

fn row_text(t: &VtTerminal, row: u32) -> String {
    let mut text = String::new();
    t.read_plain_rows(row..row + 1, false, &mut text).unwrap();
    text.trim_end().to_owned()
}

#[test]
fn prompt_marks_survive_reflow() {
    let mut t = terminal(90, 60);
    let mut effects = Effects::default();
    t.feed(&session(), &mut effects);
    let tracked: Vec<_> = effects
        .prompts
        .iter()
        .filter(|m| m.kind == PromptKind::PromptStart)
        .map(|m| {
            t.track(ScreenPoint {
                col: 0,
                ..m.at.unwrap()
            })
            .unwrap()
        })
        .collect();
    let before = prompt_rows(&t);
    t.resize(TermSize::new(40, 60, 8, 20), &mut Effects::default())
        .unwrap();
    let after = prompt_rows(&t);
    assert_eq!(before.len(), 6);
    assert_eq!(after.len(), 6, "every prompt keeps its mark: {after:?}");
    for (n, &row) in after.iter().take(5).enumerate() {
        assert!(
            row_text(&t, row).starts_with(&format!("λ ❯ echo {n} ")),
            "row {row}"
        );
    }
    let moved: Vec<_> = tracked.iter().map(|id| t.resolve(*id).unwrap().row).collect();
    assert_eq!(moved, after, "tracked prompt cells follow the reflow");
    let mut golden = format!("prompt rows at 90 columns: {before:?}\nprompt rows at 40 columns: {after:?}\n");
    for row in &after {
        writeln!(golden, "{row}: {}", row_text(&t, *row)).unwrap();
    }
    check_golden("reflow", &golden);
}

#[test]
fn progress_reports_and_directory_forms() {
    let mut t = terminal(40, 4);
    let reports: &[(&[u8], ProgressState, Option<u8>)] = &[
        (b"\x1b]9;4;1;10\x07", ProgressState::Set, Some(10)),
        (b"\x1b]9;4;1;50\x1b\\", ProgressState::Set, Some(50)),
        (b"\x1b]9;4;3\x07", ProgressState::Indeterminate, None),
        (b"\x1b]9;4;2;80\x07", ProgressState::Error, Some(80)),
        (b"\x1b]9;4;4;80\x07", ProgressState::Pause, Some(80)),
        (b"\x1b]9;4;0\x07", ProgressState::Remove, None),
    ];
    let mut golden = String::new();
    for (bytes, state, percent) in reports {
        let mut effects = Effects::default();
        t.feed(bytes, &mut effects);
        let progress = effects.progress.unwrap();
        assert_eq!(
            (progress.state, progress.percent),
            (*state, *percent),
            "{bytes:?}"
        );
        writeln!(golden, "progress {:?} {:?}", progress.state, progress.percent).unwrap();
    }
    let directories: &[(&[u8], Option<&str>)] = &[
        (b"\x1b]7;file://pc/home/me/src\x07", Some("/home/me/src")),
        (b"\x1b]7;file:///tmp/with%20space\x1b\\", Some("/tmp/with space")),
        (b"\x1b]7;file://elsewhere/srv\x07", None),
        (b"\x1b]7;kitty-shell-cwd://pc/opt/x\x07", Some("/opt/x")),
        (b"\x1b]9;9;/var/tmp\x07", Some("/var/tmp")),
        (b"\x1b]1337;CurrentDir=/usr/share\x07", Some("/usr/share")),
    ];
    for (bytes, want) in directories {
        let mut effects = Effects::default();
        t.feed(bytes, &mut effects);
        let [raw] = effects.cwds.as_slice() else {
            panic!("expected one report for {bytes:?}");
        };
        let parsed = parse_cwd(raw, "pc");
        assert_eq!(parsed.as_deref().map(|p| p.to_str().unwrap()), *want, "{raw}");
        writeln!(golden, "cwd {raw:?} -> {parsed:?}").unwrap();
    }
    check_golden("progress-cwd", &golden);
}

fn rows_text(t: &VtTerminal, rows: std::ops::Range<u32>) -> String {
    let mut text = String::new();
    let mut row = rows.start;
    while row < rows.end {
        let read = t.read_plain_rows(row..rows.end, true, &mut text).unwrap();
        if read == 0 {
            break;
        }
        row += read;
    }
    text
}

/// `tests/data/vt/osc133/README.md` records how the shell streams were made.
#[test]
fn the_shell_integration_marks_every_command() {
    for shell in ["bash", "zsh"] {
        let stream = fs::read(repo_path(&format!("tests/data/vt/osc133/{shell}.raw"))).unwrap();
        let mut t = terminal(80, 24);
        let mut marks: Vec<PromptMark> = Vec::new();
        let mut cwds = Vec::new();
        for chunk in stream.chunks(64) {
            let mut effects = Effects::default();
            t.feed(chunk, &mut effects);
            marks.extend(effects.prompts);
            cwds.extend(effects.cwds.iter().filter_map(|raw| parse_cwd(raw, "host")));
        }
        let letters: String = marks.iter().map(|m| letter(m.kind)).collect();
        assert_eq!(
            letters, "ABCDABCDABABCDABC",
            "{shell}: echo hi, false, an empty Enter (no block), cd /tmp, exit"
        );
        let commands = t.command_blocks(0..24);
        assert_eq!(
            commands
                .iter()
                .filter_map(|b| b.command.finished.map(|(_, code)| code))
                .collect::<Vec<_>>(),
            [Some(0), Some(1), Some(0)],
            "{shell}: each completed command retains its own result"
        );
        assert_eq!(commands[0].command.line.as_deref(), Some("echo hi"));
        let exits: Vec<_> = marks.iter().filter_map(|m| exit_of(m.kind)).collect();
        assert_eq!(exits, [0, 1, 0], "{shell}: each command's status");
        assert_eq!(
            cwds.first().map(|p| p.display().to_string()).as_deref(),
            Some("/work/demo")
        );
        assert_eq!(
            cwds.last().map(|p| p.display().to_string()).as_deref(),
            Some("/tmp")
        );
        let output = marks[2].at.unwrap();
        let (start, end) = t.select_output(output).expect("the first command's output");
        let shown = rows_text(&t, start.row..end.row + 1);
        assert_eq!(shown.trim(), "hi", "{shell}: the output of echo hi");
        let input = marks[1].at.unwrap();
        let mut typed = String::new();
        t.read_cells(input, t.size().cols, &mut typed).unwrap();
        assert_eq!(typed.trim_end(), "echo hi", "{shell}: the input from its B mark");

        let mut golden = String::new();
        for mark in &marks {
            let at = mark.at.unwrap();
            writeln!(
                golden,
                "mark {} {},{} exit={:?}",
                letter(mark.kind),
                at.row,
                at.col,
                exit_of(mark.kind)
            )
            .unwrap();
        }
        for cwd in &cwds {
            writeln!(golden, "cwd {}", cwd.display()).unwrap();
        }
        writeln!(
            golden,
            "output {},{}..{},{}",
            start.row, start.col, end.row, end.col
        )
        .unwrap();
        check_golden_in("tests/data/vt/osc133", shell, &golden);
    }
}

#[test]
fn command_boundaries_follow_the_primary_grid_and_resume_after_clear() {
    let mut vt = terminal(16, 4);
    let mut effects = Effects::default();
    let prompt = "\x1b]133;A\x07$ \x1b]133;B\x07";
    vt.feed(
        b"\x1b]7;file:///old\x07\x1b]133;A\x07$ \x1b]7;file:///one\x07\x1b]133;B\x07a-very-long-command\r\n\x1b]133;C\x07",
        &mut effects,
    );
    let active = vt.last_shell_command().unwrap();
    assert_eq!(active.line.as_deref(), Some("a-very-long-command"));
    assert_eq!(active.cwd.as_deref(), Some("file:///one"));
    assert!(active.finished.is_none());
    vt.feed(b"one\r\n\x1b[?1049h\x1b[2Jalt\x1b]133;A\x07", &mut effects);
    assert!(vt.command_block(None).is_none());
    vt.feed(b"\x1b[?1049l\x1b]133;D;2\x07", &mut effects);
    let finished = vt.command_block(None).unwrap();
    assert_eq!(finished.command.started, active.started);
    assert_eq!(finished.command.finished.unwrap().1, Some(2));
    vt.resize(TermSize::new(9, 4, 8, 20), &mut effects).unwrap();
    let reflowed = vt.command_block(None).unwrap();
    assert_eq!(
        rows_text(&vt, reflowed.output.start.row..reflowed.output.end.row).trim(),
        "one"
    );
    assert_eq!(reflowed.command, finished.command);
    vt.feed(
        format!(
            "\x1b[2J\x1b[H\x1b[3J\x1b]7;file:///two\x07{prompt}true\r\n\x1b]133;C\x07\x1b]133;D;0\x07{prompt}"
        )
        .as_bytes(),
        &mut effects,
    );
    let success = vt.command_block(None).unwrap();
    assert_eq!(success.command.line.as_deref(), Some("true"));
    assert_eq!(success.command.finished.unwrap().1, Some(0));
    assert_eq!(success.command.cwd.as_deref(), Some("file:///two"));
    assert!(vt.shell_input().is_some());
}

#[test]
fn cmd_marks_without_c_or_status_keep_output_and_do_not_reuse_an_exit_code() {
    let mut vt = terminal(80, 12);
    let mut e = Effects::default();
    let prompt = "\x1b]133;A\x07C:\\>\x1b]133;B\x07";
    vt.feed(format!("{prompt}cmd /c exit 2\r\n\x1b]133;C\x07\x1b]133;D;2\x07{prompt}echo ok\r\nok\r\n\x1b]133;D\x07{prompt}").as_bytes(), &mut e);
    let block = vt.command_block(None).unwrap();
    assert_eq!(block.command.line.as_deref(), Some("echo ok"));
    assert!(
        block.command.started.is_none(),
        "no pre-execution time was reported"
    );
    assert_eq!(block.command.finished.unwrap().1, None);
    assert_eq!(
        rows_text(&vt, block.output.start.row..block.output.end.row).trim(),
        "ok"
    );
    vt.feed(format!("\r\n\x1b]133;D\x07{prompt}").as_bytes(), &mut e);
    assert_eq!(
        vt.last_shell_command(),
        Some(block.command),
        "empty Enter keeps the result"
    );
}
