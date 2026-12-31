// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The quick terminal stays attached while hidden but cannot be the current frame.
//! Its own class keeps it out of a plain `ned -c`.
//! Sessions omit this frame. The first toggle after a restart creates it again.

use std::sync::Arc;

use ned_base::{BufferId, FrameId};
use ned_display::keys::{Key, KeySeq, parse_keys};
use ned_display::{QuickEdge, QuickSpec};

use super::frames;
use super::{Frontend, open_new_frame};
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::cx::Cx;
use crate::editor::{Editor, RouteChange};
use crate::option::store::{self, SetRequest};
use crate::option::{OptScope, OptType, Source, opt};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;
use crate::view::frame::{FRAME_CLASS, FRAME_DECORATIONS, FRAME_MAXIMIZED, WindowParam, to_windows};

crate::declare_options! {
    /// The global key that shows and hides the quick terminal (`\[quick_terminal.toggle]`) whatever
    /// application has the focus, as Ghostty's `global:` keybinds do: one chord, Command written `s-`
    /// (`C-M-t`, `<f12>`, or `s-` with the backtick key; `s-` is the Windows key on Windows). None by
    /// default. On macOS and Windows ned registers it with the system and needs no permission; a key
    /// another application holds is refused (Windows Terminal holds Win-` while it runs), and `Messages`
    /// says so. Where the window manager places drop-down terminals (Linux), bind its own key instead.
    /// Applies live.
    pub QUICK_TERMINAL_KEY: Option<Arc<str>> = "quick_terminal.key", default None, scopes GLOBAL,
        flags PERSIST, type OptType::Optional(Box::new(OptType::Key)), example Some(Arc::from("s-`")),
        apply apply_key;
    /// The buffer name for the next quick terminal. Leave unset for automatic naming.
    /// Changing it leaves the current terminal's name alone.
    pub QUICK_TERMINAL_NAME: Option<Arc<str>> = "quick_terminal.name", default None, scopes GLOBAL,
        flags PERSIST, example Some(Arc::from("quake")), apply check_name;
    /// The screen edge the quick terminal slides from: `top` (the default), `bottom`, `left` or `right`.
    /// Read each time it shows.
    pub QUICK_TERMINAL_POSITION: Arc<str> = "quick_terminal.position", default Arc::from(QuickEdge::Top.name()),
        scopes GLOBAL, flags PERSIST, type position_values(), example Arc::from(QuickEdge::Bottom.name()),
        apply redraw;
    /// How much of the screen the quick terminal takes from its edge, in percent: its height at the top or
    /// the bottom, its width at the left or the right (Ghostty's `quick-terminal-size`). Read each time it
    /// shows.
    pub QUICK_TERMINAL_SIZE: u32 = "quick_terminal.size", default 50, scopes GLOBAL, flags PERSIST,
        type OptType::Int { min: 10, max: 100 }, example 40, apply redraw;
    /// Whether the quick terminal hides when another window takes the focus, as Ghostty's does by
    /// default. Off, it stays until `\[quick_terminal.toggle]` hides it.
    pub QUICK_TERMINAL_AUTOHIDE: bool = "quick_terminal.autohide", default true, scopes GLOBAL,
        flags PERSIST, example false, apply redraw;
    /// The quick terminal's own frame options, `NAME=VALUE` as `ned -c --set` takes them
    /// (`frame.opacity=80`, `frame.padding_x=8`, `font.size=12`): given to its frame when it is made, so
    /// they apply from its first frame. Each must be an option a frame may have; one that is not, or whose
    /// value does not fit, is refused here.
    pub QUICK_TERMINAL_FRAME_OPTIONS: Vec<Arc<str>> = "quick_terminal.frame_options", default Vec::new(),
        scopes GLOBAL, flags PERSIST, type OptType::List(Box::new(OptType::Str)),
        example vec![Arc::from("frame.opacity=80")], apply check_frame_options;
}

pub const QUICK_CLASS: &str = "ned-quick";

pub const TOGGLE: &str = "quick_terminal.toggle";

#[derive(Debug, Default)]
struct Quick {
    frame: Option<FrameId>,
    terminal: Option<BufferId>,
    shown: bool,
}

fn position_values() -> OptType {
    OptType::Enum(Arc::from(QuickEdge::ALL.map(|edge| Arc::from(edge.name()))))
}

pub fn quick_frame(ed: &Editor) -> Option<FrameId> {
    ed.ext
        .get::<Quick>()
        .and_then(|quick| quick.frame)
        .filter(|frame| ed.frames.contains_key(*frame))
}

pub fn hidden(ed: &Editor, frame: FrameId) -> bool {
    quick_frame(ed) == Some(frame) && !ed.ext.get::<Quick>().is_some_and(|quick| quick.shown)
}

/// The core asked the panel to hide but its window still has the keyboard.
pub(crate) fn hiding(ed: &Editor) -> bool {
    ed.ext.get::<Quick>().is_some_and(|quick| {
        !quick.shown
            && quick
                .frame
                .and_then(|id| ed.frames.get(id))
                .is_some_and(|f| f.focused)
    })
}

pub fn quick_spec(ed: &Editor, frame: FrameId) -> Option<QuickSpec> {
    if quick_frame(ed) != Some(frame) {
        return None;
    }
    let (buffer, view) = (ned_base::BufferId::default(), ned_base::ViewId::default());
    let edge = QuickEdge::from_name(&opt(ed, QUICK_TERMINAL_POSITION, buffer, view)).unwrap_or_default();
    Some(QuickSpec {
        shown: ed.ext.get::<Quick>().is_some_and(|quick| quick.shown),
        edge,
        size: u8::try_from(opt(ed, QUICK_TERMINAL_SIZE, buffer, view).min(100)).unwrap_or(50),
        autohide: opt(ed, QUICK_TERMINAL_AUTOHIDE, buffer, view),
    })
}

pub fn toggle_now(cx: &mut Cx<'_>) -> CmdResult {
    match quick_frame(cx.editor()) {
        Some(frame) => {
            let ed = cx.editor();
            let quick = ed.ext.get_or_default::<Quick>();
            let shown = !quick.shown;
            // A retained terminal can be killed after its exit event has already run.
            let terminal = quick.terminal;
            if shown && terminal.and_then(|b| ed.buffers.get(b)).is_none() {
                start_shell(cx, frame)?;
            }
            set_shown(cx.editor(), frame, shown);
            Ok(())
        }
        None => make(cx),
    }
}

pub fn key_pressed(cx: &mut Cx<'_>) {
    if let Err(err) = toggle_now(cx) {
        cx.editor().message(format!("quick_terminal.key: {err}"));
    }
}

pub fn focus_left(cx: &mut Cx<'_>, frame: FrameId) {
    let ed = cx.editor();
    let shown = ed.ext.get::<Quick>().is_some_and(|quick| quick.shown);
    let autohide = opt(
        ed,
        QUICK_TERMINAL_AUTOHIDE,
        Default::default(),
        Default::default(),
    );
    if quick_frame(ed) == Some(frame) && shown && autohide {
        set_shown(ed, frame, false);
    }
}

pub fn leave_quick_terminal(cx: &mut Cx<'_>) -> Result<bool, CmdError> {
    let ed = cx.editor();
    let Some(quick) = quick_frame(ed).filter(|frame| Some(*frame) == ed.focused_frame()) else {
        return Ok(false);
    };
    let frame = frames::current_except(ed, Some(quick))
        .ok_or_else(|| CmdError::user("No editor frame for this location"))?;
    let view = ed
        .focused_view(frame)
        .and_then(|v| crate::view::side::main_window(ed, v))
        .ok_or_else(|| CmdError::user("No editor window for this location"))?;
    focus_left(cx, quick);
    let ed = cx.editor();
    // Hiding already makes the editor current. Keep the panel's focus until it lets go.
    if !hidden(ed, quick) {
        frames::focus(ed, frame);
    }
    crate::view::ops::select(ed, view)?;
    super::raise(ed, frame);
    Ok(true)
}

/// Only headless frames need to move focus themselves.
fn set_shown(ed: &mut Editor, frame: FrameId, shown: bool) {
    ed.ext.get_or_default::<Quick>().shown = shown;
    crate::project::watch::windows_changed(ed);
    if !shown {
        crate::decor::preedit::Compositions::clear_frame(ed, frame);
    }
    if super::native_windows(ed) {
        // Stop the typing bypass now, even before the UI sees the new spec.
        ed.routing_changed(RouteChange::Focus);
    } else if shown {
        frames::focus(ed, frame);
    } else if let Some(f) = ed.frames.get_mut(frame) {
        f.focused = false;
        if let Some(next) = super::current(ed) {
            frames::focus(ed, next);
        } else {
            ed.routing_changed(RouteChange::Focus);
        }
    }
    ed.dirty_mut().geometry = true;
}

/// Check before buffer cleanup chooses a replacement. If a prompt still owns the frame,
/// keep its origin alive and check the layout again when the prompt closes.
pub fn terminal_exited(
    cx: &mut Cx<'_>,
    buffer: BufferId,
    had_input: bool,
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    let ed = cx.editor();
    let quick = ed.ext.get::<Quick>().and_then(|q| q.terminal) == Some(buffer);
    let frame = if quick {
        quick_frame(ed)?
    } else {
        let owner = ed.buffers.get(buffer)?.ext.get::<super::TerminalWindow>()?;
        super::matches_attachment(ed, owner.frame, owner.attachment).then_some(owner.frame)?
    };
    let prompt = ed
        .prompts
        .keys()
        .find(|&id| crate::prompt::buffer::frame_of(ed, id) == Some(frame));
    if let Some(id) = prompt {
        return crate::prompt::buffer::closed(ed, id);
    }
    let layout = &ed.frames[frame];
    if !layout.floats.is_empty() || layout.tabs.len() != 1 {
        return None;
    }
    let windows = layout.tabs[0].windows();
    if windows.len() != 1 || ed.views.get(windows[0]).is_none_or(|v| v.buffer != buffer) {
        return None;
    }
    if !quick {
        let attachment = layout.attachment;
        // A terminal-only launch never took ownership of the parked workspace.
        if frames::parked(ed).is_some() && (super::persistent(ed) || frames::has_other_window(ed, frame)) {
            frames::discard(cx, frame);
        } else if matches!(frames::close_frame(cx, frame), Err(frames::CloseError::Sole))
            && let Some(feed) = cx.editor().ext.get::<crate::runtime::feed::InputFeed>()
        {
            feed.close_window(frame, attachment);
        }
    } else if frames::current_except(ed, Some(frame)).is_some() {
        let _ = frames::close_frame(cx, frame);
    } else {
        // Keep the only frame usable after exit. A shell that failed before the first
        // keystroke must wait for another toggle, or it could restart in a loop.
        ed.ext.get_or_default::<Quick>().terminal = None;
        if !had_input || hidden(ed, frame) || start_shell(cx, frame).is_err() {
            set_shown(cx.editor(), frame, false);
        }
    }
    None
}

fn start_shell(cx: &mut Cx<'_>, frame: FrameId) -> CmdResult {
    let ed = cx.editor();
    let Some(starter) = ed.reg.hooks.term_starter.clone() else {
        return Err(CmdError::user("this ned runs no terminals"));
    };
    let view = ed.focused_view(frame).ok_or(CmdError::Cancelled)?;
    let dir = crate::view::buffer_dir(ed, view);
    let name = opt(ed, QUICK_TERMINAL_NAME, Default::default(), view);
    let terminal = starter.prepare(cx, &[], &dir, view, name.as_deref().map(str::trim));
    (terminal.launch)(cx)?;
    cx.editor().ext.get_or_default::<Quick>().terminal = Some(terminal.buffer);
    Ok(())
}

fn make(cx: &mut Cx<'_>) -> CmdResult {
    let values = frame_values(cx.editor())?;
    let frame = open_new_frame(cx, Frontend::Gui, None).map_err(|err| CmdError::user(err.to_string()))?;
    *cx.editor().ext.get_or_default::<Quick>() = Quick {
        frame: Some(frame),
        terminal: None,
        shown: true,
    };
    let made = (|| {
        for (option, value) in values {
            let request = SetRequest {
                option,
                scope: OptScope::Frame(frame),
                value: Some(value),
                source: Source::Session,
            };
            store::set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))?;
        }
        start_shell(cx, frame)
    })();
    if let Err(err) = made {
        cx.editor().ext.get_or_default::<Quick>().frame = None;
        frames::discard(cx, frame);
        return Err(err);
    }
    Ok(())
}

/// Apply user options last so they can override the quick terminal defaults.
fn frame_values(ed: &Editor) -> Result<Vec<(ned_base::OptionId, Value)>, CmdError> {
    let any_frame = OptScope::Frame(FrameId::default());
    let fixed = [
        (FRAME_CLASS.name, QUICK_CLASS),
        (FRAME_DECORATIONS.name, "false"),
        (FRAME_MAXIMIZED.name, "false"),
    ];
    let listed = opt(
        ed,
        QUICK_TERMINAL_FRAME_OPTIONS,
        Default::default(),
        Default::default(),
    );
    let mut values = Vec::new();
    for (name, text) in fixed {
        values.push(
            store::from_text(ed, name, text, &any_frame).map_err(|err| CmdError::user(err.to_string()))?,
        );
    }
    for entry in &listed {
        values.push(frame_value(ed, entry, &any_frame)?);
    }
    Ok(values)
}

fn frame_value(ed: &Editor, entry: &str, scope: &OptScope) -> Result<(ned_base::OptionId, Value), CmdError> {
    let Some((name, text)) = entry.split_once('=') else {
        return Err(CmdError::user(format!("{entry:?} is not NAME=VALUE")));
    };
    store::from_text(ed, name.trim(), text.trim(), scope)
        .map_err(|err| CmdError::user(format!("{entry:?}: {err}")))
}

fn check_frame_options(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let any_frame = OptScope::Frame(FrameId::default());
    if let Some(Value::List(entries)) = args.first() {
        for entry in entries.iter() {
            let text = entry.as_str().unwrap_or_default();
            frame_value(ed, text, &any_frame)?;
        }
    }
    Ok(Value::Nil)
}

fn check_name(_cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(name) = args.first().and_then(Value::as_str) {
        crate::term::clean_terminal_name(name)?;
    }
    Ok(Value::Nil)
}

fn one_chord(desc: &str) -> Result<Key, CmdError> {
    match parse_keys(desc) {
        Ok(KeySeq::Keys(keys)) if keys.len() == 1 => Ok(keys[0]),
        _ => Err(CmdError::user(format!("{desc:?} is not one key"))),
    }
}

fn apply_key(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let key = match args.first().and_then(Value::as_str) {
        Some(desc) => Some(one_chord(desc)?),
        None => None,
    };
    to_windows(cx, WindowParam::QuickTerminalKey(key));
    Ok(Value::Nil)
}

fn redraw(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    cx.editor().dirty_mut().geometry = true;
    Ok(Value::Nil)
}

pub(crate) fn recorded(ed: &Editor, frame: FrameId) -> bool {
    quick_frame(ed) != Some(frame)
}

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(
        CommandDef::anywhere(
            TOGGLE,
            "Show the quick terminal, a terminal that drops from the screen's edge over any application, \
             or hide it; quick_terminal.key does the same from anywhere.",
            Handler::Sync(|cx, _, _| toggle_now(cx)),
        )
        .only_on("macOS and Windows", ned_platform::quick::SUPPORTED)
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    Ok(())
}
