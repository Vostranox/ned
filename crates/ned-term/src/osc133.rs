// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! OSC 133 prompt navigation and command selection. Scan scrollback off the core,
//! releasing the engine lock between pages so long histories don't stall output.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, CancelToken, Pos, ViewId};
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::redisplay::modeline;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Editor, Handler};

use ned_text::Text;
use ned_vt::scrollback::PAGE_ROWS;
use ned_vt::{PromptRow, RowFacts, ScreenPoint, TerminalBackend};

use crate::manager;
use crate::record::TerminalShared;
use crate::{command, copy, text};

/// Format nonzero status once on receipt since the mode line reads it on every check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failed(pub(crate) Arc<str>);

/// A wrapped prompt can mark several rows. Only its first row is a jump target.
fn starts_prompt(facts: &RowFacts) -> bool {
    facts.prompt == PromptRow::Prompt && !facts.wrap_continuation
}

fn facts_of(
    shared: &TerminalShared,
    rows: Range<u32>,
    cancel: &CancelToken,
) -> Result<Vec<RowFacts>, CmdError> {
    let mut facts = Vec::with_capacity(rows.len());
    let mut row = rows.start;
    while row < rows.end {
        cancel.check()?;
        let to = rows.end.min(row.saturating_add(PAGE_ROWS));
        let read = shared
            .with_backend(|vt| {
                let before = facts.len();
                let read = vt.read_row_facts(row..to, &mut facts)?;
                let page = &mut facts[before..];
                // Shell padding can wrap onto a new prompt after unterminated output.
                if page.iter().any(|f| f.wrap_continuation) {
                    let blocks = vt.command_blocks(row..row + read);
                    let prompts = blocks.iter().filter_map(|b| b.prompt.map(|p| p.row));
                    for start in prompts.chain(vt.shell_prompt_rows().map(|r| r.start)) {
                        if let Some(f) = start.checked_sub(row).and_then(|n| page.get_mut(n as usize))
                            && f.wrap_continuation
                        {
                            f.prompt = PromptRow::Prompt;
                            f.wrap_continuation = false;
                        }
                    }
                }
                Ok::<_, ned_vt::VtError>(read)
            })
            .map_err(|_| changed())?;
        if read == 0 || read > to - row {
            return Err(changed());
        }
        row += read;
    }
    Ok(facts)
}

fn changed() -> CmdError {
    CmdError::user("The terminal rows changed while reading them")
}

fn off_the_rows() -> CmdError {
    CmdError::user("Point is on no row of the terminal")
}

pub(crate) fn total_rows(shared: &TerminalShared) -> u32 {
    let total = shared.with_backend(|vt| vt.scrollbar().total);
    text::clamp_row(total)
}

/// Forward excludes `from`, backward includes it.
fn prompt_row(
    shared: &TerminalShared,
    from: u32,
    forward: bool,
    cancel: &CancelToken,
) -> Result<Option<u32>, CmdError> {
    if shared.with_backend(|vt| vt.screen() == ned_vt::Screen::Alternate) {
        return Ok(None);
    }
    if forward {
        return first_row(
            shared,
            from.saturating_add(1)..total_rows(shared),
            starts_prompt,
            cancel,
        );
    }
    let mut end = from.saturating_add(1);
    while end > 0 {
        let start = end.saturating_sub(PAGE_ROWS);
        let facts = facts_of(shared, start..end, cancel)?;
        if let Some(at) = facts.iter().rposition(starts_prompt) {
            return Ok(Some(start + text::clamp_row(at as u64)));
        }
        end = start;
    }
    Ok(None)
}

fn first_row(
    shared: &TerminalShared,
    rows: Range<u32>,
    matches: fn(&RowFacts) -> bool,
    cancel: &CancelToken,
) -> Result<Option<u32>, CmdError> {
    let mut start = rows.start;
    while start < rows.end {
        let end = rows.end.min(start.saturating_add(PAGE_ROWS));
        let facts = facts_of(shared, start..end, cancel)?;
        if let Some(at) = facts.iter().position(matches) {
            return Ok(Some(start + text::clamp_row(at as u64)));
        }
        start = end;
    }
    Ok(None)
}

pub(crate) async fn off_core<T: Send + 'static>(
    core: &AsyncCx,
    scan: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CmdError> {
    core.services()
        .cpu
        .run(Prio::Interactive, CancelToken::detached(), move |_| scan())
        .await
        .map_err(|_| CmdError::user("The terminal's screen could not be read"))
}

pub(crate) fn head_cell(ed: &mut Editor, b: BufferId, view: ViewId) -> Option<ScreenPoint> {
    let text = text::current(ed, b)?;
    point_in(ed, b, view, &text).map(|(cell, _)| cell)
}

fn point_in(
    ed: &mut Editor,
    b: BufferId,
    view: ViewId,
    text: &text::TermText,
) -> Option<(ScreenPoint, text::RowLayout)> {
    let base = text::flushed_buffer(ed, b)?.text().clone();
    let pos = ed.views.get(view).filter(|v| v.buffer == b)?.sels.primary().head;
    cell_in(text, &base, pos)
}

/// Read the cell and its row layout under the same engine lock.
fn cell_in(text: &text::TermText, base: &Text, pos: Pos) -> Option<(ScreenPoint, text::RowLayout)> {
    text.with_engine(base, |vt, place| {
        let place = place?;
        let cell = copy::cell(base, &place, pos, vt.size().cols)?;
        Some((cell, place.look.row_layout()))
    })
}

/// A scan can outlive its view or row layout. Check both before using the returned cells.
async fn select_at_point(
    core: &AsyncCx,
    inv: &Invocation,
    scan: impl FnOnce(
        &TerminalShared,
        ScreenPoint,
        &CancelToken,
    ) -> Result<(ScreenPoint, Option<ScreenPoint>), CmdError>
    + Send
    + 'static,
) -> CmdResult {
    let (text, head, layout) = core.update(|cx| {
        let ed = cx.editor();
        let text = text::current(ed, inv.buffer).ok_or_else(manager::not_terminal)?;
        let (head, layout) = point_in(ed, inv.buffer, inv.view, &text).ok_or_else(off_the_rows)?;
        // Keep quit active and later motions behind this one even on a slow scan.
        cx.gate().keep_until_prompt(inv.id);
        Ok::<_, CmdError>((text, head, layout))
    })??;
    let term = Arc::clone(text.shared());
    let work = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
            let result = scan(&term, head, cancel);
            crate::pty_handler::after_reads(&term);
            result
        });
    tokio::pin!(work);
    let (head, mark) = tokio::select! {
        biased;
        result = &mut work => result,
        () = core.services().clock.sleep(modeline::RUNNING_SHOWN_AFTER) => {
            let _activity = modeline::running(core, "terminal.marks", "Search terminal")?;
            work.await
        }
    }??;
    inv.cancel.check()?;
    core.update(|cx| {
        let ed = cx.editor();
        let same = manager::buffer_of(ed, text.shared()) == Some(inv.buffer)
            && ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer)
            && text.row_layout() == layout
            && copy::active(ed, inv.buffer);
        let spot = |cell| copy::Spot { cell, layout };
        (same && copy::select_cells(cx, inv.buffer, inv.view, spot(head), mark.map(spot)))
            .then_some(())
            .ok_or_else(changed)
    })?
}

/// A backward jump includes the current prompt row when point is past its first column.
fn jump(core: AsyncCx, inv: Invocation, forward: bool) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        select_at_point(&core, &inv, move |shared, head, cancel| {
            let from = if forward || head.col > 0 {
                head.row
            } else {
                head.row.saturating_sub(1)
            };
            let row = prompt_row(shared, from, forward, cancel)?
                .filter(|&row| forward || row < head.row || head.col > 0)
                .ok_or_else(|| {
                    CmdError::user(if forward {
                        "No later prompt"
                    } else {
                        "No earlier prompt"
                    })
                })?;
            Ok((ScreenPoint { row, col: 0 }, None))
        })
        .await
    })
}

fn after(end: ScreenPoint) -> ScreenPoint {
    ScreenPoint {
        row: end.row,
        col: end.col.saturating_add(1),
    }
}

/// Bounds are inclusive. Without a tracked block, infer output from the unmarked rows
/// between prompts, stopping at the cursor if there is no next prompt.
fn output_at(
    shared: &TerminalShared,
    at: ScreenPoint,
    cancel: &CancelToken,
) -> Result<Option<(ScreenPoint, ScreenPoint)>, CmdError> {
    if let Some(block) = selection_block(shared, at) {
        return Ok(last_cell(&block.output).map(|last| (block.output.start, last)));
    }
    let Some(prompt) = prompt_row(shared, at.row, false, cancel)? else {
        return Ok(None);
    };
    let limit = prompt_row(shared, at.row, true, cancel)?
        .unwrap_or_else(|| shared.with_backend(|vt| vt.cursor().row).saturating_add(1));
    if at.row >= limit {
        return Ok(None);
    }
    let first = first_row(
        shared,
        prompt.saturating_add(1)..limit,
        |f| f.prompt == PromptRow::None,
        cancel,
    )?;
    Ok(first.map(|row| {
        (
            ScreenPoint { row, col: 0 },
            ScreenPoint {
                row: limit - 1,
                col: u16::MAX,
            },
        )
    }))
}

/// Beyond a hard line break, further input is indistinguishable from output when the
/// shell omits the output mark, as cmd does.
fn on_input_line(vt: &ned_vt::Backend, input: ScreenPoint) -> bool {
    let cursor = vt.cursor();
    input <= cursor
        && (input.row..cursor.row).all(|row| vt.row_facts(row + 1).is_ok_and(|f| f.wrap_continuation))
}

/// Shells that mark only the prompt start leave the cursor at the input start until typing begins.
pub(crate) fn waiting_input(vt: &ned_vt::Backend) -> Option<ScreenPoint> {
    vt.shell_input()
        .or_else(|| vt.cursor_at_prompt().then(|| vt.cursor()))
        .filter(|&input| on_input_line(vt, input))
}

/// On a fresh prompt, copy mode can leave point on the input. Use the preceding command.
fn selection_block(shared: &TerminalShared, at: ScreenPoint) -> Option<ned_vt::CommandBlock> {
    shared.with_backend(|vt| {
        vt.command_block(Some(at)).or_else(|| {
            let input = vt.shell_input().filter(|&input| on_input_line(vt, input))?;
            (input.row <= at.row && at.row <= vt.cursor().row)
                .then(|| vt.command_block(None))
                .flatten()
        })
    })
}

/// The final included cell of a half-open command interval.
fn last_cell(range: &Range<ScreenPoint>) -> Option<ScreenPoint> {
    if range.is_empty() {
        return None;
    }
    let end = range.end;
    Some(if end.col > 0 {
        ScreenPoint {
            col: end.col - 1,
            ..end
        }
    } else {
        ScreenPoint {
            row: end.row.checked_sub(1)?,
            col: u16::MAX,
        }
    })
}

fn missing_marks(shared: &TerminalShared) -> CmdError {
    shared.with_backend(|vt| CmdError::user(if vt.screen() == ned_vt::Screen::Alternate {
        "The shell's prompt marks are on the primary screen. Leave the full-screen program to use them."
    } else if vt.command_block(None).is_some() {
        "These rows are outside the shell's marked commands. Move to a marked command or run the next one at the prompt."
    } else if vt.last_shell_command().is_some() {
        "The last marked command's rows were cleared or trimmed from scrollback. Run a command at the next prompt."
    } else if vt.shell_input().is_some() {
        "The shell is at its first marked prompt. Run a command to mark its output."
    } else {
        "This shell has sent no command marks since startup. Check terminal.shell_integration and the shell's prompt hooks."
    }))
}

fn on_fresh_prompt(vt: &ned_vt::Backend, at: ScreenPoint) -> bool {
    let Some(input) = waiting_input(vt) else {
        return false;
    };
    let continues = |row| {
        vt.row_facts(row)
            .is_ok_and(|f| f.prompt != PromptRow::None && !starts_prompt(&f))
    };
    at.row <= vt.cursor().row && (at.row..input.row).rev().all(|row| continues(row + 1))
}

/// Never fall back to the last command on unrelated scrollback rows.
fn command_at(vt: &ned_vt::Backend, at: Option<ScreenPoint>) -> Option<ned_vt::CommandBlock> {
    let Some(at) = at else {
        return vt.command_block(None);
    };
    vt.command_block(Some(at)).or_else(|| {
        vt.command_block(None).filter(|last| {
            on_fresh_prompt(vt, at) || (last.command.finished.is_none() && last.output.start <= at)
        })
    })
}

fn capture_command(
    shared: &TerminalShared,
    at: Option<ScreenPoint>,
    cwd: std::path::PathBuf,
    start: &std::path::Path,
    cancel: &CancelToken,
) -> Result<ned_core::term::CommandOutput, CmdError> {
    let (block, size) = shared
        .with_backend(|vt| Some((command_at(vt, at)?, vt.size())))
        .ok_or_else(|| missing_marks(shared))?;
    let line = block
        .command
        .line
        .ok_or_else(|| CmdError::user("The shell did not mark a complete command line"))?;
    let (end, exit) = block
        .command
        .finished
        .ok_or_else(|| CmdError::user("This command is still running"))?;
    let dir = block
        .command
        .cwd
        .as_ref()
        .and_then(|raw| crate::pty_handler::reported_directory(start, raw))
        .unwrap_or(cwd);
    let output = crate::api::read_range(crate::api::cell_rows(&block.output), cancel, |page, out| {
        shared.with_backend(|vt| crate::api::read_cells(vt, &block.output, page, out))
    })
    .map_err(|err| match err {
        CmdError::Cancelled => err,
        _ => missing_marks(shared),
    })?;
    let stable = shared.with_backend(|vt| {
        vt.size() == size
            && command_at(vt, at).is_some_and(|now| {
                now.command.finished == block.command.finished && now.output == block.output
            })
    });
    if !stable {
        return Err(CmdError::user(
            "The terminal rows changed while copying the command output. Try again.",
        ));
    }
    Ok(ned_core::term::CommandOutput {
        line,
        dir,
        output,
        exit,
        elapsed: block.command.started.map(|start| end.duration_since(start)),
        ended: std::time::SystemTime::now()
            .checked_sub(end.elapsed())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
    })
}

fn to_compile(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let _offer = core.keep_interruptible(&inv.cancel);
        let (text, point, dir, start) = core.update(|cx| -> Result<_, CmdError> {
            let ed = cx.editor();
            let b = inv.buffer;
            ed.flush(b);
            let text = text::current(ed, b).ok_or_else(manager::not_terminal)?;
            let point = matches!(
                manager::state(ed, b),
                Some(ned_display::TermState::Copy | ned_display::TermState::Exited)
            )
            .then(|| point_in(ed, b, inv.view, &text).ok_or_else(off_the_rows))
            .transpose()?;
            let dir = ed.buffers.get(b).ok_or_else(manager::not_terminal)?.dir.clone();
            let start = manager::start_dir(ed, b);
            ed.message("Copying terminal output to compilation. Use \\[keyboard.quit_dwim] to cancel.");
            Ok((text, point, dir, start))
        })??;
        let _activity =
            ned_core::redisplay::modeline::running(&core, "terminal.to_compile", "Copy terminal output")?;
        let shared = Arc::clone(text.shared());
        let at = point.map(|(cell, _)| cell);
        let output = core
            .services()
            .cpu
            .run(Prio::Interactive, inv.cancel.clone(), move |cancel| {
                let result = capture_command(&shared, at, dir, &start, cancel);
                crate::pty_handler::after_reads(&shared);
                result
            })
            .await;
        core.update(|cx| {
            if inv.cancel.is_cancelled() {
                return Err(CmdError::Cancelled);
            }
            // After reflow even a missing mark describes a different row.
            if point.is_some_and(|(_, layout)| text.row_layout() != layout) {
                return Err(changed());
            }
            let output = output??;
            let import = cx
                .editor()
                .ext
                .get::<ned_core::term::ImportCommandOutput>()
                .copied()
                .ok_or_else(|| CmdError::user("The compilation feature is unavailable"))?;
            (import.0)(cx, output).map(drop)
        })?
    })
}

pub(crate) async fn output_off_core(
    core: &AsyncCx,
    shared: Arc<TerminalShared>,
    at: ScreenPoint,
) -> Result<Option<(ScreenPoint, ScreenPoint)>, CmdError> {
    off_core(core, move || {
        let result = output_at(&shared, at, &CancelToken::never());
        crate::pty_handler::after_reads(&shared);
        result
    })
    .await?
}

fn select_output(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        select_at_point(&core, &inv, |shared, head, cancel| {
            let (start, end) = output_at(shared, head, cancel)?.ok_or_else(|| {
                if selection_block(shared, head).is_some_and(|b| b.output.is_empty()) {
                    CmdError::user("This command produced no output")
                } else {
                    missing_marks(shared)
                }
            })?;
            Ok((after(end), Some(start)))
        })
        .await
    })
}

fn command_rows(
    shared: &TerminalShared,
    head: ScreenPoint,
    cancel: &CancelToken,
) -> Result<(u32, u32), CmdError> {
    if let Some(block) = selection_block(shared, head) {
        let first = block
            .prompt
            .or(block.input)
            .ok_or_else(|| missing_marks(shared))?;
        let last = last_cell(&(first..block.output.end)).ok_or_else(|| missing_marks(shared))?;
        return Ok((first.row, last.row));
    }
    let first = prompt_row(shared, head.row, false, cancel)?.ok_or_else(|| missing_marks(shared))?;
    let last = match prompt_row(shared, head.row, true, cancel)? {
        Some(next) => next.saturating_sub(1).max(first),
        None => shared.with_backend(|vt| vt.cursor().row).max(first),
    };
    Ok((first, last))
}

fn select_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        select_at_point(&core, &inv, |shared, head, cancel| {
            let (first, last) = command_rows(shared, head, cancel)?;
            let end = ScreenPoint {
                row: last,
                col: u16::MAX,
            };
            Ok((end, Some(ScreenPoint { row: first, col: 0 })))
        })
        .await
    })
}

pub(crate) fn exit_note(ed: &mut Editor, b: BufferId, code: Option<i32>) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        if let Some(code) = code.filter(|code| *code != 0) {
            buffer.ext.insert(Failed(Arc::from(format!("✗ {code}"))));
        } else {
            buffer.ext.remove::<Failed>();
        }
    }
}

/// Leave the inherited motion bindings active until the shell sends marks.
fn prompts_marked(k: &KeyCtx<'_>) -> bool {
    manager::entry(k.editor(), k.buffer()).is_some_and(|e| e.marked)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        StaticPlace::States(&[crate::state::COPY_MAP]),
        "terminal.prompt_next",
        "In a terminal's copy state (`terminal.copy_mode`): move point to the next shell prompt (OSC 133).",
        Handler::Async(|core, inv, _| jump(core, inv, true)),
    )?;
    command(
        reg,
        StaticPlace::States(&[crate::state::COPY_MAP]),
        "terminal.prompt_previous",
        "In a terminal's copy state (`terminal.copy_mode`): move point to the start of this shell prompt, \
         else the previous one (OSC 133).",
        Handler::Async(|core, inv, _| jump(core, inv, false)),
    )?;
    command(
        reg,
        StaticPlace::States(&[crate::state::COPY_MAP]),
        "terminal.select_output",
        "In a terminal's copy state (`terminal.copy_mode`): select the output of the command at point (OSC \
         133).",
        Handler::Async(select_output),
    )?;
    command(
        reg,
        StaticPlace::States(&[crate::state::COPY_MAP]),
        "terminal.select_command",
        "In a terminal's copy state (`terminal.copy_mode`): select the command at point with its prompt and \
         output (OSC 133).",
        Handler::Async(select_command),
    )?;
    command(
        reg,
        StaticPlace::Modes(&[crate::state::TERM_MODE]),
        "terminal.to_compile",
        "In a terminal (`\\[terminal.switch]`): open the last command, or in copy state (`terminal.copy_mode`) the one at point, and its output in a compilation buffer. Use \\[compile.recompile] to run it again in its original directory.",
        Handler::Async(to_compile),
    )?;
    map::define_predicate(reg, "terminal.prompts_marked", Predicate::Key(prompts_marked))?;
    Ok(())
}

#[cfg(test)]
#[cfg(feature = "ghostty")]
mod tests {
    use super::*;

    #[test]
    fn missing_rows_and_cancelled_prompt_searches_are_not_absent_marks() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let term = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        let end = total_rows(&term);
        let token = CancelToken::detached();
        assert!(facts_of(&term, end - 1..end + 1, &token).is_err());
        token.cancel();
        assert!(matches!(
            prompt_row(&term, end - 1, false, &token),
            Err(CmdError::Cancelled)
        ));
    }

    fn with_terminal<T>(output: &str, check: impl FnOnce(&TerminalShared) -> T) -> T {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let term = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        term.with_backend(|vt| vt.feed(output.as_bytes(), &mut ned_vt::Effects::default()));
        check(&term)
    }

    #[test]
    fn a_prompt_after_wrapped_padding_starts_its_own_command() {
        let padding = " ".repeat(usize::from(ned_vt::TermSize::default().cols));
        let output = format!(
            "{padding} \r\x1b]133;A\x07$ \x1b]133;B\x07echo two\r\n\x1b]133;C\x07two\r\n\x1b]133;D;0\x07"
        );
        with_terminal(&output, |term| {
            let cancel = CancelToken::never();
            assert_eq!(prompt_row(term, 0, true, &cancel).unwrap(), Some(1));
            assert_eq!(prompt_row(term, 2, false, &cancel).unwrap(), Some(1));
        });
    }

    fn opened(output: &str, row: Option<u32>) -> Result<String, String> {
        let at = row.map(|row| ScreenPoint { row, col: 0 });
        let captured = with_terminal(output, |term| {
            capture_command(term, at, Default::default(), "".as_ref(), &CancelToken::never())
        });
        match captured {
            Ok(command) => Ok(command.line.to_string()),
            Err(CmdError::User(message)) => Err(message.to_string()),
            Err(err) => panic!("{err}"),
        }
    }

    #[test]
    fn rows_of_a_running_command_without_an_output_mark_open_no_other_command() {
        // cmd marks its prompt (A), its input (B) and the end of a command (D), not where output starts.
        const PROMPT: &str = "\x1b]133;D\x07\x1b]133;A\x07C:\\>\x1b]133;B\x07";
        let one = format!("{PROMPT}one\r\nout\r\n{PROMPT}");
        assert_eq!(opened(&one, Some(2)).as_deref(), Ok("one"), "a fresh prompt");
        let long = format!("{one}{}", "x".repeat(200));
        assert_eq!(
            opened(&long, Some(3)).as_deref(),
            Ok("one"),
            "input of several rows"
        );
        // Rows 2 and 3 belong to `two` even though cmd sent no output mark.
        let running = format!("{one}two\r\nprogress");
        for row in 2..=3 {
            let message = opened(&running, Some(row)).expect_err("no command");
            assert!(
                message.contains("outside the shell's marked"),
                "row {row}: {message}"
            );
        }
        with_terminal(&running, |term| {
            for row in 2..=3 {
                let block = selection_block(term, ScreenPoint { row, col: 0 });
                assert!(block.is_none(), "row {row}: select_output takes `one`");
            }
        });
    }
}
