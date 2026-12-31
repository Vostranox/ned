// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Screen regions for detection rules. Split the snapshot once per evaluation.
//! Region boundaries follow herdr's engine 3 so its manifests match the same text.

use std::fmt;

use ned_core::registry::{RegisterError, Registrar};

const MAX_TOP_LINES: usize = u16::MAX as usize;

pub const TOP_LINES_ENGINE: u32 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Input<'a> {
    /// The active screen with soft wraps joined.
    pub screen: &'a str,
    /// The last OSC 0/2 title, raw (a spinner glyph included).
    pub title: &'a str,
    /// The last OSC 9;4 payload (`4;N;…`).
    pub progress: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Region {
    WholeRecent,
    BottomLines(usize),
    BottomNonEmptyLines(usize),
    TopNonEmptyLines(usize),
    AfterLastHorizontalRule,
    PromptBoxBody,
    AbovePromptBox,
    LastNonEmptyAbovePromptBox,
    AfterLastPromptMarker,
    BeforeCurrentPromptMarker,
    WholeRecentWithoutCurrentPromptMarker,
    CurrentPromptBlockMarker,
    /// Includes the marker line.
    AfterCurrentPromptBlockMarker,
    OscTitle,
    OscProgress,
}

const NAMED: [(&str, Region); 12] = [
    ("whole_recent", Region::WholeRecent),
    ("after_last_horizontal_rule", Region::AfterLastHorizontalRule),
    ("prompt_box_body", Region::PromptBoxBody),
    ("above_prompt_box", Region::AbovePromptBox),
    (
        "last_non_empty_above_prompt_box",
        Region::LastNonEmptyAbovePromptBox,
    ),
    ("after_last_prompt_marker", Region::AfterLastPromptMarker),
    ("before_current_prompt_marker", Region::BeforeCurrentPromptMarker),
    (
        "whole_recent_without_current_prompt_marker",
        Region::WholeRecentWithoutCurrentPromptMarker,
    ),
    ("current_prompt_block_marker", Region::CurrentPromptBlockMarker),
    (
        "after_current_prompt_block_marker",
        Region::AfterCurrentPromptBlockMarker,
    ),
    ("osc_title", Region::OscTitle),
    ("osc_progress", Region::OscProgress),
];

impl Region {
    pub fn parse(spec: &str) -> Result<Region, String> {
        let spec = spec.trim();
        if let Some(&(_, region)) = NAMED.iter().find(|(name, _)| *name == spec) {
            return Ok(region);
        }
        if let Some(n) = count(spec, "bottom_lines") {
            return Ok(Region::BottomLines(n));
        }
        if let Some(n) = count(spec, "bottom_non_empty_lines") {
            return Ok(Region::BottomNonEmptyLines(n));
        }
        top_count(spec)
            .map(Region::TopNonEmptyLines)
            .ok_or_else(|| spec.to_owned())
    }

    pub fn reads_screen(self) -> bool {
        !matches!(self, Region::OscTitle | Region::OscProgress)
    }

    pub fn extract<'a>(self, snapshot: &Snapshot<'a>) -> &'a str {
        let lines = &snapshot.lines;
        match self {
            Region::OscTitle => snapshot.input.title,
            Region::OscProgress => snapshot.input.progress,
            Region::WholeRecent => snapshot.text(),
            Region::BottomLines(n) => snapshot.after_start_of(lines.len().saturating_sub(n)),
            Region::BottomNonEmptyLines(n) => bottom_non_empty(snapshot, n),
            Region::TopNonEmptyLines(n) => top_non_empty(snapshot, n),
            Region::AfterLastHorizontalRule => after_last_rule(snapshot),
            Region::PromptBoxBody => prompt_box_body(snapshot).unwrap_or(""),
            Region::AbovePromptBox => above_prompt_box(snapshot),
            Region::LastNonEmptyAbovePromptBox => last_non_empty_line(above_prompt_box(snapshot)),
            Region::AfterLastPromptMarker => match lines.iter().rposition(|l| codex_prompt_line(l)) {
                Some(at) => snapshot.after_start_of(at + 1),
                None => snapshot.text(),
            },
            Region::BeforeCurrentPromptMarker => match current_prompt(lines) {
                Some(at) => snapshot.before_line(at),
                None => snapshot.text(),
            },
            Region::WholeRecentWithoutCurrentPromptMarker => match current_prompt(lines) {
                Some(_) => "",
                None => snapshot.text(),
            },
            Region::CurrentPromptBlockMarker => current_prompt_block_marker(lines).map_or("", |at| lines[at]),
            Region::AfterCurrentPromptBlockMarker => {
                current_prompt_block_marker(lines).map_or("", |at| snapshot.after_start_of(at))
            }
        }
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Region::BottomLines(n) => write!(f, "bottom_lines({n})"),
            Region::BottomNonEmptyLines(n) => write!(f, "bottom_non_empty_lines({n})"),
            Region::TopNonEmptyLines(n) => write!(f, "top_non_empty_lines({n})"),
            named => {
                let name = NAMED
                    .iter()
                    .find(|(_, region)| region == named)
                    .map_or("whole_recent", |(name, _)| name);
                f.write_str(name)
            }
        }
    }
}

fn count(spec: &str, name: &str) -> Option<usize> {
    spec.strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')?
        .parse()
        .ok()
}

fn top_count(spec: &str) -> Option<usize> {
    let digits = spec
        .strip_prefix("top_non_empty_lines")?
        .strip_prefix('(')?
        .strip_suffix(')')?;
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n <= MAX_TOP_LINES)
}

#[derive(Clone, Debug)]
pub struct Snapshot<'a> {
    input: Input<'a>,
    lines: Vec<&'a str>,
    /// Byte offsets account for both LF and CRLF.
    starts: Vec<usize>,
}

impl<'a> Snapshot<'a> {
    pub fn new(input: Input<'a>) -> Snapshot<'a> {
        let mut lines = Vec::new();
        let mut starts = Vec::new();
        let mut at = 0;
        for piece in input.screen.split_inclusive('\n') {
            starts.push(at);
            at += piece.len();
            let line = piece
                .strip_suffix('\n')
                .map_or(piece, |line| line.strip_suffix('\r').unwrap_or(line));
            lines.push(line);
        }
        Snapshot { input, lines, starts }
    }

    pub fn input(&self) -> Input<'a> {
        self.input
    }

    fn text(&self) -> &'a str {
        self.input.screen
    }

    fn line_start(&self, index: usize) -> usize {
        self.starts.get(index).copied().unwrap_or(self.input.screen.len())
    }

    fn after_start_of(&self, index: usize) -> &'a str {
        &self.input.screen[self.line_start(index)..]
    }

    fn before_line(&self, index: usize) -> &'a str {
        &self.input.screen[..self.line_start(index)]
    }
}

fn bottom_non_empty<'a>(snapshot: &Snapshot<'a>, n: usize) -> &'a str {
    let start = snapshot
        .lines
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, l)| !l.trim().is_empty())
        .take(n)
        .last()
        .map(|(at, _)| at);
    start.map_or("", |at| snapshot.after_start_of(at))
}

fn top_non_empty<'a>(snapshot: &Snapshot<'a>, n: usize) -> &'a str {
    let end = snapshot
        .lines
        .iter()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .take(n)
        .last()
        .map(|(at, _)| at);
    end.map_or("", |at| snapshot.before_line(at + 1))
}

fn after_last_rule<'a>(snapshot: &Snapshot<'a>) -> &'a str {
    match snapshot.lines.iter().rposition(|l| horizontal_rule(l)) {
        Some(at) => snapshot.after_start_of(at + 1),
        None => snapshot.text(),
    }
}

/// The second-to-last horizontal rule: the top border of Claude Code's input box.
fn prompt_box_top(lines: &[&str]) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, l)| horizontal_rule(l))
        .nth(1)
        .map(|(at, _)| at)
}

fn prompt_box_body<'a>(snapshot: &Snapshot<'a>) -> Option<&'a str> {
    let lines = &snapshot.lines;
    let top = prompt_box_top(lines)?;
    let end = lines[top + 1..]
        .iter()
        .position(|l| horizontal_rule(l))
        .map_or(lines.len(), |at| top + 1 + at);
    Some(&snapshot.input.screen[snapshot.line_start(top + 1)..snapshot.line_start(end)])
}

fn above_prompt_box<'a>(snapshot: &Snapshot<'a>) -> &'a str {
    match prompt_box_top(&snapshot.lines) {
        Some(top) => snapshot.before_line(top),
        None => snapshot.text(),
    }
}

fn last_non_empty_line(text: &str) -> &str {
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("")
}

/// A titled rule such as `─── Session ───` needs at least three leading bars.
pub fn horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    let run = trimmed.chars().take_while(|&c| c == '─').count();
    if run == 0 {
        return false;
    }
    let rest = &trimmed[run * '─'.len_utf8()..];
    rest.trim_start().is_empty() || run >= 3
}

fn current_prompt_block_marker(lines: &[&str]) -> Option<usize> {
    let prompt = current_prompt(lines)?;
    lines[..prompt].iter().rposition(|l| codex_block_marker(l))
}

fn codex_prompt_line(line: &str) -> bool {
    line == "›" || line.starts_with("› ")
}

fn codex_block_marker(line: &str) -> bool {
    line.starts_with(['•', '■', '✗', '✓'])
}

/// The current Codex prompt: the last prompt line with no block marker after it.
fn current_prompt(lines: &[&str]) -> Option<usize> {
    let at = lines.iter().rposition(|l| codex_prompt_line(l))?;
    (!lines[at + 1..].iter().any(|l| codex_block_marker(l))).then_some(at)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(region: &str, screen: &str) -> String {
        let snapshot = Snapshot::new(Input {
            screen,
            title: "⠋ Working",
            progress: "4;1;50",
        });
        Region::parse(region).unwrap().extract(&snapshot).to_owned()
    }

    #[test]
    fn regions_select_the_expected_text() {
        let lines = "a\n\nb\nc\n\nd\n";
        let prompt = "● Done\n──────────\n❯ fix it\n──────────\n  ? for shortcuts\n";
        let before = "• Ran tests\nWorking (3s • esc to interrupt)\n";
        let working = "• Ran tests\nWorking (3s • esc to interrupt)\n› Ask Codex\n";
        let answered = "› old prompt\n✓ answered\n";
        for (region, screen, expected) in [
            ("bottom_lines(2)", lines, "\nd\n"),
            ("bottom_non_empty_lines(2)", lines, "c\n\nd\n"),
            ("bottom_non_empty_lines(9)", lines, lines),
            ("top_non_empty_lines(2)", lines, "a\n\nb\n"),
            ("bottom_non_empty_lines(1)", "\n \n", ""),
            ("after_last_horizontal_rule", prompt, "  ? for shortcuts\n"),
            ("prompt_box_body", prompt, "❯ fix it\n"),
            ("above_prompt_box", prompt, "● Done\n"),
            ("last_non_empty_above_prompt_box", prompt, "● Done"),
            ("prompt_box_body", "no rules\n", ""),
            ("after_last_prompt_marker", working, ""),
            ("before_current_prompt_marker", working, before),
            ("whole_recent_without_current_prompt_marker", working, ""),
            ("current_prompt_block_marker", working, "• Ran tests"),
            ("after_current_prompt_block_marker", working, working),
            ("whole_recent_without_current_prompt_marker", answered, answered),
            ("osc_title", "screen", "⠋ Working"),
            ("osc_progress", "screen", "4;1;50"),
        ] {
            assert_eq!(cut(region, screen), expected, "{region} on {screen:?}");
        }
        assert!(!Region::OscTitle.reads_screen());
        assert!(Region::PromptBoxBody.reads_screen());
        assert!(horizontal_rule("─── Session ───"));
        assert!(horizontal_rule("  ─  "));
        assert!(!horizontal_rule("── text"));
        assert!(!horizontal_rule("text ───"));
    }
}
