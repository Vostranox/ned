// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Edit shell input in a prompt from copy state. A shell prompt alone must not switch
//! states because the shell may need Escape for its own vi mode.

mod edit;
mod input;
mod mirror;
mod place;

use ned_base::{BufferId, ViewId};
use ned_core::Editor;
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_display::TermState;
use ned_vt::TerminalBackend;

pub(crate) use self::edit::PendingEdit;
use crate::{copy, manager, state, text};

ned_core::declare_options! {
    /// At an integrated shell prompt, the insert keys in copy state open the line editor at the cursor.
    /// This is on by default. To turn it off, set `ned.opt.terminal.line_mode = false` in `init.lua`.
    /// Use `\<terminal-input>\[terminal.copy_mode]` to enter copy state.
    /// The shell shows the line as you edit it.
    /// Use `\<prompt>\[prompt.submit]` to run it, `\[prompt.abort]` to restore it or
    /// `\<terminal-line-edit>\[terminal.line_to_shell]` for shell completion.
    /// In char state the program keeps `ESC`. Shells without ned's integration keep their keys.
    pub LINE_MODE: bool = "terminal.line_mode", default true, scopes GLOBAL | PROJECT | BUFFER, example false;
}

fn on(ed: &Editor, b: BufferId) -> bool {
    opt(ed, LINE_MODE, b, ViewId::default())
}

fn in_command(ed: &Editor, b: BufferId) -> bool {
    on(ed, b) && input::runs_command(ed, b) && state::of(ed, b) == Some(TermState::Copy)
}

fn line_prompt(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let b = k.buffer();
    on(ed, b) && input::input_start(ed, b).is_ok() && state::of(ed, b) == Some(TermState::Copy)
}

/// Let the scheme's insert keys take precedence over overlapping char-mode bindings.
fn no_line_hold(k: &KeyCtx<'_>) -> bool {
    !line_prompt(k) && !in_command(k.editor(), k.buffer())
}

/// At a line mode prompt, `terminal.copy_escape` yields to the normal state's binding.
fn no_line_prompt(k: &KeyCtx<'_>) -> bool {
    !line_prompt(k)
}

/// Copy keys that resume typing elsewhere only edit on the shell's input line.
fn line_at_point(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let b = k.buffer();
    on(ed, b) && manager::entry(ed, b).is_some_and(|entry| entry.input_file.is_some()) && on_prompt_line(k)
}

fn on_prompt_line(k: &KeyCtx<'_>) -> bool {
    let ed = k.editor();
    let b = k.buffer();
    if state::of(ed, b) != Some(TermState::Copy) || !manager::entry(ed, b).is_some_and(|entry| entry.marked) {
        return false;
    }
    let (Some(view), Some(buffer), Some(text)) = (
        k.view().and_then(|v| ed.views.get(v)),
        ed.buffers.get(b),
        text::of(ed, b),
    ) else {
        return false;
    };
    at_or_below_input(&text, buffer.text(), view.sels.primary().head)
}

/// A resize can move both rows. Read them together, using the width of that grid.
fn at_or_below_input(text: &text::TermText, base: &ned_text::Text, head: usize) -> bool {
    text.with_engine(base, |vt, place| {
        let start = vt.shell_input()?;
        let head = copy::cell(base, &place?, head, vt.size().cols)?;
        Some(head.row >= start.row)
    })
    .unwrap_or(false)
}

/// Keep the remap during commands so insert can give the foreground program the keys.
fn edits_line(k: &KeyCtx<'_>) -> bool {
    line_prompt(k) || on_prompt_line(k) || in_command(k.editor(), k.buffer())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    edit::install(reg)?;
    map::define_predicate(reg, "terminal.line_prompt", Predicate::Key(line_prompt))?;
    map::define_predicate(reg, "terminal.line_at_point", Predicate::Key(line_at_point))?;
    map::define_predicate(reg, "terminal.no_line_prompt", Predicate::Key(no_line_prompt))?;
    map::define_predicate(reg, "terminal.no_line_hold", Predicate::Key(no_line_hold))?;
    map::define_predicate(reg, "terminal.edits_line", Predicate::Key(edits_line))?;
    Ok(())
}
