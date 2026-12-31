// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Char state and the terminal prefix follow Ghostty and tmux bindings.
//! The prefix inherits `leader` and `global-override` even though char state turns that layer off.
//! The dispatcher consumes quit during a prefix before `[t]` can send it to the program.

use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CommandId, ViewId};
use ned_core::clipboard;
use ned_core::command::args::{ArgValue, Args};
use ned_core::command::dispatch::run_nested;
use ned_core::command::invocation::{Invocation, InvokeOrigin};
use ned_core::command::{StaticPlace, cancellable};
use ned_core::keymap::layer::OVERRIDE_MAP;
use ned_core::keymap::map::{self, Binding};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::option::opt;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::config::{WindowConfig, remember_zoom, unzoom};
use ned_core::view::{Axis, ops, side};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Handler};
use ned_display::{KeyInput, TermState};

use crate::api::{self, Scope};
use crate::bypass::{send_spec, text_arg};
use crate::manager::{self, Placement, TermInput, Writes};
use crate::{command, shell_integration, state};

pub const PREFIX_MAP: &str = "leader:terminal-input";

const LEADER_MAP: &str = "leader";

const NED_CHORDS: [&str; 4] = ["M-o", "M-r", "M-s", "M-t"];

ned_core::declare_options! {
    /// Which of the chords `M-o M-r M-s M-t` a terminal's char state keeps for ned: each runs the command the
    /// `global-override` place binds to it, and the terminal prefix (`keys.leader_alt`) sends it to the program. A
    /// chord left out goes to the program, and the terminal prefix runs the command. Only a plain command
    /// runs: a chord bound there to anything else (a prefix, a condition) always goes to the program. A key
    /// scheme without `inherits` has to bind the chords to `terminal.reserved_chord` itself.
    pub CHAR_RESERVED: Vec<Arc<str>> = "terminal.char_reserved",
        default NED_CHORDS.iter().map(|&chord| Arc::from(chord)).collect(), scopes GLOBAL;
}

fn reserved_chord(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let chord =
            text_arg(&args, 0).ok_or_else(|| CmdError::user("terminal.reserved_chord needs a chord"))?;
        let prefixed = text_arg(&args, 1).as_deref() == Some("prefixed");
        let call = core.read(|r| {
            let ed = r.editor();
            let kept = opt(ed, CHAR_RESERVED, inv.buffer, inv.view)
                .iter()
                .any(|c| **c == *chord);
            (kept != prefixed).then(|| override_call(ed, &chord)).flatten()
        })?;
        match call {
            Some((command, args)) => run_nested(&core, &inv, command, InvokeOrigin::Key, args).await,
            None => core.update(|cx| send_spec(cx, inv.buffer, &chord))?,
        }
    })
}

fn override_call(ed: &Editor, chord: &str) -> Option<(CommandId, Option<Args>)> {
    let key = *ned_display::parse_keys(chord).ok()?.keys().first()?;
    let keymaps = &ed.reg.keymaps;
    let Binding::Command(call) = keymaps.get(keymaps.id(OVERRIDE_MAP)?)?.lookup(key)? else {
        return None;
    };
    let commands = &ed.reg.commands;
    let command = commands.id(&call.name)?;
    let definition = commands.get(command);
    let args = call.args.as_ref().map(|values| {
        let spec = |i: usize| definition.and_then(|def| def.args.get(i));
        Args(
            values
                .iter()
                .enumerate()
                .map(|(i, value)| ArgValue::of_value(spec(i), value, commands))
                .collect(),
        )
    });
    Some((command, args))
}

#[derive(Clone, Copy)]
pub(crate) enum Paste {
    Clipboard,
    ClipboardOrKill,
    Kill,
}

/// Hold typing until the asynchronous clipboard read and paste finish.
pub(crate) fn paste(core: AsyncCx, inv: Invocation, source: Paste) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let writes = Writes::begin(&core, inv.buffer).await?;
        let read = match source {
            Paste::Kill => None,
            _ => Some(cancellable(&inv.cancel, clipboard::read_for_paste(&core)).await),
        };
        core.update(|cx| {
            let sent = (|| {
                let ed = cx.editor();
                writes.buffer(ed)?;
                inv.cancel.check()?;
                let text = match read {
                    Some(read) if matches!(source, Paste::Clipboard) => read??.text(ed)?,
                    Some(read) => read??.terminal_yank(ed)?,
                    None => None,
                }
                .filter(|s| !s.is_empty());
                let text = match source {
                    Paste::Clipboard => text.ok_or_else(|| CmdError::user("The clipboard is empty"))?,
                    _ => text
                        .or_else(|| ed.kill.iter().next().map(KillEntry::joined))
                        .ok_or_else(|| CmdError::user("Nothing to paste: the kill ring is empty"))?,
                };
                inv.cancel.check()?;
                writes.paste(cx, text)
            })();
            if sent.is_err() {
                writes.leave_draft(cx.editor());
            }
            writes.end(cx.editor());
            sent?;
            if !matches!(source, Paste::Clipboard)
                && state::of(cx.editor(), inv.buffer) == Some(TermState::Copy)
            {
                state::set(cx, inv.buffer, TermState::Char)?;
            }
            Ok(())
        })?
    })
}

fn launch_root(ed: &Editor, b: BufferId) -> Option<&std::path::Path> {
    Some(&ed.buffers.get(b)?.ext.get::<manager::LaunchProject>()?.root)
}

/// A shell keeps its launch project even if it has changed directory.
fn cycle(core: AsyncCx, inv: Invocation, steps: isize) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let root = core.read(|r| launch_root(r.editor(), inv.buffer).map(ToOwned::to_owned))?;
        let root = if let Some(root) = root {
            root
        } else {
            let dir = core
                .read(|r| inv.directory(r.editor()))?
                .ok_or(CmdError::Cancelled)?;
            ned_core::project::root::find_root(&core, &dir)
                .await?
                .map_or_else(|| ned_core::project::root::normalize(&dir), |r| r.dir)
        };
        core.update(|cx| {
            let ed = cx.editor();
            let list: Vec<_> = manager::buffers(ed)
                .iter()
                .copied()
                .filter(|&b| launch_root(ed, b) == Some(&root))
                .collect();
            if list.is_empty() {
                return Err(CmdError::user("No terminal"));
            }
            let at = list.iter().position(|&b| b == inv.buffer);
            let len = isize::try_from(list.len()).unwrap_or(isize::MAX);
            let next = match at {
                Some(at) => (isize::try_from(at).unwrap_or(0) + steps).rem_euclid(len),
                None => 0,
            };
            let b = list[usize::try_from(next).unwrap_or(0)];
            if b == inv.buffer {
                ed.message("No other terminal in this project");
            } else {
                ed.show_buffer(inv.view, b);
            }
            Ok(())
        })?
    })
}

fn send_quoted(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let shared = core.read(|r| manager::live(r.editor(), inv.buffer))??;
        let key = prompt::read_key(&core, Asker::of(&inv), "Send key: ").await?;
        let press = KeyInput::try_spec(&key.to_string())
            .ok()
            .and_then(|mut presses| (!presses.is_empty()).then(|| presses.remove(0)))
            .ok_or_else(|| CmdError::user(format!("{key} has no terminal encoding")))?;
        core.update(|cx| {
            let b = manager::buffer_of(cx.editor(), &shared).ok_or(CmdError::Cancelled)?;
            manager::send_in_turn(cx, b, TermInput::Key(press))
        })?
    })
}

fn copy_select(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let name =
            text_arg(&args, 0).ok_or_else(|| CmdError::user("terminal.copy_select needs a command"))?;
        let command = core.update(|cx| {
            let command = cx
                .editor()
                .reg
                .commands
                .id(&name)
                .ok_or_else(|| CmdError::user(format!("{name} is not defined")))?;
            state::set(cx, inv.buffer, TermState::Copy)?;
            Ok::<_, CmdError>(command)
        })??;
        run_nested(&core, &inv, command, InvokeOrigin::Key, None).await
    })
}

fn previous_window(ed: &Editor, view: ViewId) -> Option<ViewId> {
    let tab = ed.focused_frame().and_then(|f| ed.frames.get(f))?.tab()?;
    tab.windows()
        .into_iter()
        .filter(|&v| v != view)
        .max_by_key(|&v| ed.views.get(v).map_or(0, |v| v.used))
}

fn cd_previous(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let dir = core.read(|r| {
            let ed = r.editor();
            let previous = previous_window(ed, inv.view)?;
            Some(ned_core::view::buffer_dir(ed, previous))
        })?;
        let dir = dir.ok_or_else(|| CmdError::user("No other window"))?;
        api::cd(&core, inv.buffer, &dir, api::Evidence::NotBusy, &inv.cancel).await
    })
}

fn capture_buffer(core: AsyncCx, inv: Invocation, scope: Scope) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { api::capture_buffer(&core, &inv, inv.buffer, scope).await })
}

fn copy_output(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let scope = match (args.len(), text_arg(&args, 0).as_deref()) {
            (0, _) => Scope::LastOutput,
            (1, Some("command")) => Scope::LastCommand,
            _ => return Err(CmdError::Cancelled),
        };
        let text = api::marked_output(&core, inv.buffer, scope, &inv.cancel).await?;
        core.update(|cx| {
            let lines = text.lines().count();
            kill_new(cx, KillEntry::text(text));
            cx.editor().message(format!("Copied {lines} lines of output"));
        })?;
        Ok(())
    })
}

fn shell_here(cx: &mut Cx<'_>, inv: &Invocation, placement: Placement) -> Result<BufferId, CmdError> {
    let cwd = inv.directory(cx.editor()).ok_or(CmdError::Cancelled)?;
    let spec = manager::shell_spec(Arc::from("shell"), cwd, placement);
    manager::spawn(cx, spec)
}

fn zoom(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let frame = inv.frame;
    let f = ed.frames.get(frame).ok_or_else(|| CmdError::user("No frame"))?;
    let tab = f.tab().ok_or_else(|| CmdError::user("No tab"))?;
    let windows = side::main_count(ed, frame, f.current, tab) + tab.slots().count();
    if windows == 1 {
        return unzoom(ed, inv.view)
            .then_some(())
            .ok_or_else(|| CmdError::user("Only one window"));
    }
    let config = WindowConfig::of_tab(ed, tab);
    ops::delete_others(ed, inv.view).map_err(|err| CmdError::user(err.to_string()))?;
    let main = ops::selected(ed, frame).ok_or_else(|| CmdError::user("No window"))?;
    remember_zoom(ed, main, config);
    Ok(())
}

/// The first shell in a split or tab needs the integration scripts on disk at startup.
fn split(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let axis = match (args.len(), text_arg(&args, 0).as_deref()) {
            (0, _) | (1, Some("right")) => Axis::Horizontal,
            (1, Some("below")) => Axis::Vertical,
            _ => return Err(CmdError::Cancelled),
        };
        let view = core
            .read(|r| ops::selected(r.editor(), inv.frame))?
            .ok_or(ops::WindowError::NoWindow)?;
        shell_integration::scripts_ready(&core).await;
        inv.cancel.check()?;
        core.update(|cx| {
            let ed = cx.editor();
            if ops::selected(ed, inv.frame) != Some(view) {
                return Err(CmdError::Cancelled);
            }
            let cwd = inv.directory(ed).ok_or(CmdError::Cancelled)?;
            let new = ops::split_after(cx, view, axis, inv.prefix)?;
            ops::select(cx.editor(), new)?;
            let spec = manager::shell_spec(Arc::from("shell"), cwd, Placement::Window);
            manager::spawn_shown(cx, spec, |cx, b| {
                let ed = cx.editor();
                let view = ed.show_buffer(new, b);
                ed.views.get_mut(view)?.made_for = Some(b);
                Some(view)
            })
            .map(drop)
        })?
    })
}

fn new_tab(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        shell_integration::scripts_ready(&core).await;
        core.update(|cx| shell_here(cx, &inv, Placement::Tab).map(|_| ()))?
    })
}

/// A kept panel supplies the directory but leaves the main window for the terminal.
fn new_here(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        shell_integration::scripts_ready(&core).await;
        core.update(|cx| {
            let ed = cx.editor();
            let main = ned_core::view::side::kept(ed, inv.view).unwrap_or(inv.view);
            ned_core::view::flushed_buffer_of(ed, main)?;
            ops::select(ed, main)?;
            shell_here(cx, &inv, Placement::Window).map(drop)
        })?
    })
}

fn commands(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    command(
        reg,
        StaticPlace::Modes(&[state::TERM_MODE]),
        "terminal.paste_clipboard",
        "In a terminal (`terminal.switch`): paste the clipboard into the terminal's program, bracketed when \
         it asked for it.",
        Handler::Async(|core, inv, _| paste(core, inv, Paste::Clipboard)),
    )?;
    command(
        reg,
        StaticPlace::Anywhere,
        "terminal.next",
        "Show the next terminal of this project in this window.",
        Handler::Async(|core, inv, _| cycle(core, inv, 1)),
    )?;
    command(
        reg,
        StaticPlace::Anywhere,
        "terminal.previous",
        "Show the previous terminal of this project in this window.",
        Handler::Async(|core, inv, _| cycle(core, inv, -1)),
    )?;
    command(
        reg,
        StaticPlace::States(&[state::CHAR_MAP, state::COPY_MAP]),
        "terminal.send_quoted",
        "In a terminal, after the `keys.leader_alt` prefix: send the next key to the terminal's \
         program literally.",
        Handler::Async(send_quoted),
    )?;
    command(
        reg,
        StaticPlace::Internal,
        "terminal.prefix_cancel",
        "In a terminal, after the `keys.leader_alt` prefix: cancel the prefix.",
        Handler::Sync(|_, _, _| Ok(())),
    )?;
    command(
        reg,
        StaticPlace::Internal,
        "terminal.copy_select",
        "In a terminal, after the `keys.leader_alt` prefix: enter copy state with the selection its \
         argument's command makes.",
        Handler::Async(copy_select),
    )?;
    command(
        reg,
        StaticPlace::States(&[state::CHAR_MAP, state::COPY_MAP]),
        "terminal.cd_previous",
        "In a terminal, after the `keys.leader_alt` prefix: change the terminal's directory to the \
         previous window's, at its idle prompt.",
        Handler::Async(cd_previous),
    )?;
    command(
        reg,
        StaticPlace::States(&[state::CHAR_MAP, state::COPY_MAP]),
        "terminal.screen_to_buffer",
        "In a terminal, after the `keys.leader_alt` prefix: put the terminal's screen into the buffer \
         term-capture: NAME, replacing the text of an earlier capture.",
        Handler::Async(|core, inv, _| capture_buffer(core, inv, Scope::Visible)),
    )?;
    command(
        reg,
        StaticPlace::States(&[state::CHAR_MAP, state::COPY_MAP]),
        "terminal.history_to_buffer",
        "In a terminal, after the `keys.leader_alt` prefix: put the terminal's whole history, the \
         screen with it, into the buffer term-capture: NAME, replacing the text of an earlier capture.",
        Handler::Async(|core, inv, _| capture_buffer(core, inv, Scope::All)),
    )?;
    command(
        reg,
        StaticPlace::States(&[state::CHAR_MAP, state::COPY_MAP]),
        "terminal.copy_output",
        "In a terminal, after the `keys.leader_alt` prefix: copy the last command's output \
         (\"command\": its command line too) to the clipboard.",
        Handler::Async(copy_output),
    )?;
    command(
        reg,
        StaticPlace::Anywhere,
        "terminal.split",
        "Split the window (\"right\" or \"below\") with a new terminal in this one's directory.",
        Handler::Async(split),
    )?;
    command(
        reg,
        StaticPlace::Anywhere,
        "terminal.new_here",
        "Open a shell in the current editor window and directory.",
        Handler::Async(new_here),
    )?;
    command(
        reg,
        StaticPlace::Anywhere,
        "terminal.new_tab",
        "Open a new tab with a terminal in this one's directory.",
        Handler::Async(new_tab),
    )?;
    command(
        reg,
        StaticPlace::States(&[state::CHAR_MAP, state::COPY_MAP]),
        "terminal.zoom",
        "In a terminal, after the `keys.leader_alt` prefix: zoom this window to the whole tab, or \
         back to the layout it was zoomed from.",
        Handler::Sync(zoom),
    )?;
    command(
        reg,
        StaticPlace::Internal,
        "terminal.reserved_chord",
        "In a terminal (`terminal.switch`): run the command the given chord has in `global-override`, or \
         send the chord, as terminal.char_reserved says.",
        Handler::Async(reserved_chord),
    )
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    commands(reg)?;
    let leader = reg.keymap(LEADER_MAP);
    let global_override = reg.keymap(OVERRIDE_MAP);
    map::define(
        reg,
        PREFIX_MAP,
        Some(Arc::from(
            "The terminal prefix (`keys.leader_alt`): its own keys, then the leader, then `global-override`.",
        )),
        Some(&[leader, global_override]),
    )?;
    Ok(())
}
