// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Anchor each shell mark before later bytes can move its row.
//! Copy the command line and directory. Output stays on the grid and can be pruned.
//! Any output can supply marks, so bound both their count and the text kept.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use super::{
    PromptKind, ScannedMark, Screen, ScreenPoint, TerminalBackend, Tracked, VtTerminal, borrowed, typed,
};
use crate::ghostty;
use crate::{CommandBlock, ShellCommand};

const MAX_BLOCKS: usize = 10_000;

/// The most bytes of command lines and directories kept with them.
const MAX_TEXT: usize = 8 << 20;

#[derive(Default, Debug)]
pub(super) struct Mark(Option<Tracked>);

impl Mark {
    fn here(vt: &VtTerminal) -> Self {
        Self::at(vt, vt.cursor())
    }

    fn at(vt: &VtTerminal, at: ScreenPoint) -> Self {
        // SAFETY: the primary screen is active and the caller holds the terminal lock.
        Self(unsafe { Tracked::new(vt.raw, at) }.ok())
    }

    pub(super) fn point(&self, vt: &VtTerminal) -> Option<ScreenPoint> {
        // SAFETY: these marks belong to this live terminal, read under its lock.
        unsafe { self.0.as_ref()?.point(vt.raw) }
    }
}

#[derive(Debug)]
struct Block {
    number: u64,
    command: ShellCommand,
    prompt: Mark,
    input: Mark,
    output: Mark,
    /// The top of the screen when the output began, including any text without shell marks.
    top: Mark,
    end: Mark,
}

impl Block {
    fn text(&self) -> usize {
        [&self.command.line, &self.command.cwd]
            .into_iter()
            .flatten()
            .map(|s| s.len())
            .sum()
    }

    fn end(&self, vt: &VtTerminal) -> Option<ScreenPoint> {
        if self.command.finished.is_some() {
            self.end.point(vt)
        } else {
            Some(vt.cursor())
        }
    }

    fn resolve(&self, vt: &VtTerminal) -> Option<CommandBlock> {
        let end = self.end(vt)?;
        let (prompt, input) = (self.prompt.point(vt), self.input.point(vt));
        let start = match (self.output.point(vt), input) {
            (Some(start), _) => start,
            // Scrolling between margins can discard output while the command line stays.
            (None, Some(input)) => vt.after_command_line(input, end)?,
            // Only a pruned prefix lets the output start at the top of the grid.
            (None, None) if prompt.is_none() && self.top.0.is_some() && self.top.point(vt).is_none() => {
                ScreenPoint::default()
            }
            (None, None) => return None,
        };
        (start <= end).then(|| CommandBlock {
            command: self.command.clone(),
            prompt,
            input,
            output: start..end,
        })
    }
}

#[derive(Default, Debug)]
struct Continuation {
    prompt: Mark,
    input: Mark,
}

#[derive(Default, Debug)]
pub(super) struct History {
    blocks: VecDeque<Block>,
    /// Count directory bytes per command even when several commands share the same string.
    text: usize,
    pub(super) prompt: Mark,
    prompt_dir: Option<Arc<str>>,
    pub(super) input: Mark,
    continuations: Vec<Continuation>,
}

impl History {
    fn push(&mut self, block: Block) {
        self.text += block.text();
        self.blocks.push_back(block);
        while self.blocks.len() > MAX_BLOCKS || (self.text > MAX_TEXT && self.blocks.len() > 1) {
            self.pop_front();
        }
    }

    fn pop_front(&mut self) {
        self.text -= self.blocks.pop_front().map_or(0, |block| block.text());
    }

    fn pop_back(&mut self) {
        self.text -= self.blocks.pop_back().map_or(0, |block| block.text());
    }

    pub(super) fn running(&self) -> bool {
        self.input.0.is_none() && self.blocks.back().is_some_and(|b| b.command.finished.is_none())
    }

    pub(super) fn last(&self) -> Option<ShellCommand> {
        Some(self.blocks.back()?.command.clone())
    }

    pub(super) fn block(&self, vt: &VtTerminal, point: Option<ScreenPoint>) -> Option<CommandBlock> {
        if vt.screen() != Screen::Primary {
            return None;
        }
        match point {
            None => self.blocks.back()?.resolve(vt),
            Some(at) => {
                let i = self
                    .blocks
                    .partition_point(|b| b.end(vt).is_none_or(|end| end <= at));
                let block = self.blocks.get(i)?.resolve(vt)?;
                (at.row >= block.prompt.or(block.input).unwrap_or(block.output.start).row).then_some(block)
            }
        }
    }

    pub(super) fn numbered(&self, vt: &VtTerminal, number: u64) -> Option<CommandBlock> {
        if vt.screen() != Screen::Primary {
            return None;
        }
        let index = self
            .blocks
            .binary_search_by_key(&number, |block| block.number)
            .ok()?;
        self.blocks.get(index)?.resolve(vt)
    }

    pub(super) fn in_rows(&self, vt: &VtTerminal, rows: Range<u32>) -> Vec<CommandBlock> {
        if rows.is_empty() || vt.screen() != Screen::Primary {
            return Vec::new();
        }
        let i = self
            .blocks
            .partition_point(|b| b.end(vt).is_none_or(|end| end.row < rows.start));
        self.blocks
            .range(i..)
            .filter_map(|b| b.resolve(vt))
            .take_while(|b| b.prompt.or(b.input).unwrap_or(b.output.start).row < rows.end)
            // Silent commands still have a status at their start.
            .filter(|b| b.output.is_empty() || b.output.end.row > rows.start || b.output.end.col != 0)
            .collect()
    }
}

impl VtTerminal {
    /// Keep the public input boundary on the first line, including during a redraw.
    pub(super) fn secondary_mark(&mut self, mark: &ScannedMark) -> bool {
        if mark.secondary {
            if self.screen() != Screen::Primary {
                return true;
            }
            let at = self.cursor();
            if self
                .commands
                .continuations
                .last()
                .and_then(|last| last.prompt.point(self))
                .is_some_and(|last| last.row == at.row)
            {
                self.commands.continuations.pop();
            }
            // Keep one missing boundary on overflow. Never import a truncated line.
            if self.commands.continuations.len() <= MAX_BLOCKS {
                let prompt = if self.commands.continuations.len() == MAX_BLOCKS {
                    Mark::default()
                } else {
                    Mark::at(self, at)
                };
                self.commands.continuations.push(Continuation {
                    prompt,
                    input: Mark::default(),
                });
            }
            return true;
        }
        if mark.kind == PromptKind::CommandStart && !self.commands.continuations.is_empty() {
            if self.screen() == Screen::Primary {
                let input = Mark::here(self);
                if let Some(last) = self.commands.continuations.last_mut() {
                    last.input = input;
                }
            }
            return true;
        }
        false
    }

    pub(super) fn mark_missing_input(&mut self) {
        if self.commands.input.0.is_none()
            && self.commands.prompt.0.is_some()
            && self.screen() == Screen::Primary
            && self.commands.prompt.point(self).is_some()
        {
            self.commands.input = Mark::here(self);
        }
    }

    pub(super) fn shell_mark(&mut self, kind: PromptKind, line: Option<Arc<str>>, bash: bool) {
        if self.screen() != Screen::Primary {
            return;
        }
        match kind {
            PromptKind::PromptStart => {
                self.finish_shell_command(None);
                self.commands.continuations.clear();
                self.commands.prompt = Mark::here(self);
                self.commands.prompt_dir = self.shell_directory();
                self.commands.input = Mark::default();
            }
            PromptKind::CommandStart => {
                self.commands.input = Mark::here(self);
                self.commands.prompt_dir = self.shell_directory();
            }
            PromptKind::OutputStart => {
                let start = self.cursor();
                self.begin_shell_command(start, line, Some(Instant::now()), bash);
            }
            PromptKind::CommandEnd { exit } => {
                // cmd's PROMPT has B and D but no pre-execution hook. The echoed command
                // occupies its first logical input line; the rows after that are its output.
                if self.commands.continuations.is_empty()
                    && let Some(input) = self.commands.input.point(self)
                    && let Some(start) = self.after_command_line(input, self.cursor())
                    && let Some(line) = self.input_line(input, start)
                {
                    self.begin_shell_command(start, Some(line), None, false);
                }
                // A shell can report a status without an output mark or echo.
                // Its completion must not resolve to the preceding block.
                if !self.commands.running() {
                    self.command_number += 1;
                }
                self.finish_shell_command(exit);
            }
        }
    }

    pub(super) fn prompt_rows(&self) -> Option<Range<u32>> {
        let input = self.commands.input.point(self);
        let start = self.commands.prompt.point(self).or(input)?;
        let cursor = self.cursor();
        // Without C (cmd), output can scroll into history long before D arrives.
        // Only explicit continuation prompts extend input past a hard line break.
        let output = input
            .filter(|_| self.commands.continuations.is_empty())
            .and_then(|at| self.after_command_line(at, cursor));
        Some(start.row..output.map_or_else(|| cursor.row.saturating_add(1), |at| at.row))
    }

    fn after_command_line(&self, input: ScreenPoint, end: ScreenPoint) -> Option<ScreenPoint> {
        let mut row = input.row;
        while row < end.row {
            row += 1;
            if !self.row_facts(row).ok()?.wrap_continuation {
                return Some(ScreenPoint { row, col: 0 });
            }
        }
        None
    }

    fn begin_shell_command(
        &mut self,
        start: ScreenPoint,
        reported: Option<Arc<str>>,
        started: Option<Instant>,
        bash: bool,
    ) {
        // A prompt repaint can repeat C. A new input boundary starts a distinct command.
        if self.commands.running() {
            return;
        }
        let line = reported.or_else(|| {
            self.commands
                .input
                .point(self)
                .and_then(|at| self.input_line(at, start))
                // Without a matching history entry, only PS2 identifies a
                // second input line. Keep the output even if the line is lost.
                .filter(|line| !bash || line.matches('\n').count() == self.commands.continuations.len())
        });
        self.commands.continuations.clear();
        // The directory report can arrive anywhere in the prompt. With no C mark
        // the command has already finished, so only its saved prompt directory is reliable.
        let prompt_dir = self.commands.prompt_dir.take();
        let cwd = if started.is_some() {
            self.shell_directory().or(prompt_dir)
        } else {
            prompt_dir
        };
        let command = ShellCommand {
            line,
            cwd,
            started,
            finished: None,
        };
        self.command_number += 1;
        // If output starts on the first screen row, guard the history just above it.
        let history = self.scrollbar().total.saturating_sub(u64::from(self.size.rows));
        let top = u32::try_from(history)
            .unwrap_or(u32::MAX)
            .min(start.row.saturating_sub(1));
        let block = Block {
            number: self.command_number,
            command,
            prompt: std::mem::take(&mut self.commands.prompt),
            input: std::mem::take(&mut self.commands.input),
            output: Mark::at(self, start),
            top: Mark::at(self, ScreenPoint { row: top, col: 0 }),
            end: Mark::default(),
        };
        while self
            .commands
            .blocks
            .front()
            .is_some_and(|old| old.end.point(self).is_none())
        {
            self.commands.pop_front();
        }
        // A clear or repaint can reuse cells. Older overlapping ranges no longer describe their text.
        while self.commands.blocks.back().is_some_and(|old| {
            old.end.point(self).is_none_or(|end| end > start) || old.output.point(self) == Some(start)
        }) {
            self.commands.pop_back();
        }
        self.commands.push(block);
    }

    fn shell_directory(&self) -> Option<Arc<str>> {
        let pwd = self.datum(typed::PWD).ok()?;
        // SAFETY: the directory is borrowed from the terminal and copied before another write.
        let bytes = unsafe { borrowed(pwd.ptr, pwd.len) }.filter(|bytes| !bytes.is_empty())?;
        let last = self.commands.blocks.back().and_then(|b| b.command.cwd.as_ref());
        [self.commands.prompt_dir.as_ref(), last]
            .into_iter()
            .flatten()
            .find(|dir| dir.as_bytes() == bytes)
            .cloned()
            .or_else(|| Some(Arc::from(String::from_utf8_lossy(bytes))))
    }

    fn input_line(&self, start: ScreenPoint, end: ScreenPoint) -> Option<Arc<str>> {
        const CELL_LIMIT: u64 = 64 * 1024;

        if start >= end || (u64::from(end.row - start.row) + 1) * u64::from(self.size.cols) > CELL_LIMIT {
            return None;
        }
        let mut line = String::new();
        let mut from = start;
        for prompt in &self.commands.continuations {
            let to = prompt.prompt.point(self)?;
            let next = prompt.input.point(self)?;
            if to > next || next > end {
                return None;
            }
            self.input_piece(from, to, &mut line)?;
            line.push('\n');
            from = next;
        }
        self.input_piece(from, end, &mut line)?;
        (!line.trim().is_empty()).then(|| Arc::from(line))
    }

    fn input_piece(&self, start: ScreenPoint, end: ScreenPoint, line: &mut String) -> Option<()> {
        if start > end {
            return None;
        }
        if start == end {
            return Some(());
        }
        let last = if end.col == 0 {
            ScreenPoint {
                row: end.row.checked_sub(1)?,
                col: self.size.cols - 1,
            }
        } else {
            ScreenPoint {
                row: end.row,
                col: end.col - 1,
            }
        };
        // The first input can be pasted or recalled. After a secondary prompt a
        // hard break without another prompt can be a completion list or repaint.
        if !line.is_empty()
            && (start.row..last.row)
                .any(|row| !self.row_facts(row + 1).is_ok_and(|facts| facts.wrap_continuation))
        {
            return None;
        }
        let selection = ghostty::selection(self.grid_ref_at(start).ok()?, self.grid_ref_at(last).ok()?);
        let offset = line.len();
        // A typed space can keep a here-document delimiter in the body. Empty
        // cells at the right edge are omitted even with trimming off.
        self.format(&selection, true, false, line).ok()?;
        line.truncate(offset + line[offset..].trim_end_matches('\n').len());
        Some(())
    }

    fn finish_shell_command(&mut self, exit: Option<i32>) {
        if self
            .commands
            .blocks
            .back()
            .is_none_or(|b| b.command.finished.is_some())
        {
            return;
        }
        let end = Mark::here(self);
        if let Some(block) = self.commands.blocks.back_mut() {
            block.end = end;
            block.command.finished = Some((Instant::now(), exit));
        }
    }
}
