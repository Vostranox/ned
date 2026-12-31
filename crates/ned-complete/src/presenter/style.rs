// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Picker and completion popup styles. Border and shadow use their faces'
//! backgrounds, falling back to foregrounds.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, FrameId, TimerId, ViewId};
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::decor::namespace;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec, Height};
use ned_core::option::opt;
use ned_core::prompt::echo::MESSAGE_TIMEOUT;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
pub use ned_core::view::float::{
    CARD_BORDER_FACE as POPUP_BORDER_FACE, CARD_FILL_FACE as POPUP_FILL_FACE,
    CARD_SHADOW_FACE as POPUP_SHADOW_FACE, rounded_look,
};
use ned_core::view::float::{FloatAnchor, FloatLook, Z_DOCS, set_card};
use ned_core::{Cx, Editor};
use ned_text::{CursorRel, DecorKind, DecorScope, Decoration, Gravity, Side, StyledText};
use smallvec::smallvec;

use super::Layout;
use super::canvas::{Surface, set_float};
use crate::session;

ned_core::declare_options! {
    /// Where the `float` layout's picker shows its preview: `right` of the list or `below` it, the card's
    /// part past a divider either way (below, as wide as the list), or not at all (`off`, the default: the
    /// list alone until asked), for the sources that preview (files, buffers, locations, grep's lines);
    /// `picker.preview_toggle` (`\<picker>\[picker.preview_toggle]`) shows or hides it while a picker is open (in the `inline` and `list`
    /// layouts it previews in the window the picker came from).
    /// `picker.command_previews` gives single commands their own; help pages (the help commands' pickers show
    /// the page of the current name) show only where it puts them, never by this option. A spec's `picker`
    /// layer keeps its preview right.
    pub PREVIEW: PreviewAt = "picker.preview", default PreviewAt::Off, scopes GLOBAL, flags PERSIST,
        example PreviewAt::Right;
}

pub const PLACEHOLDER_FACE: &str = "prompt-placeholder";

pub const TAG_FACE: &str = "prompt-tag";

/// Percentage must match a renderer size step.
const TAG_HEIGHT: u16 = 90;

/// Shared by frozen queries and typed search options.
pub const CHIP_FACE: &str = "prompt-chip";

pub const LIST_RULE_FACE: &str = "prompt-list-rule";

/// The gap in pixels from the typed line to the popup and from the popup to its documentation.
const GAP: u16 = 4;

/// Match Zed's completion menu widths in logical pixels (see `docs/legal/THIRD_PARTY.d/completion.md`).
pub const POPUP_WIDTH_PX: (u32, u32) = (280, 540);

pub const DOC_WIDTH_PX: (u32, u32) = (260, 500);

/// Row limit for the documentation popup.
pub const POPUP_ROWS: usize = 12;

ned_core::option_enum! {
    /// Where the `float` layout's preview goes (`picker.preview`).
    pub enum PreviewAt {
        /// Right of the list.
        Right = "right",
        /// Below the list, the card's lower part past a divider across it, as `right` turned on its side.
        Below = "below",
        /// Nowhere.
        Off = "off",
    }
}

impl PreviewAt {
    /// Toggling on defaults to the right if previews are configured off.
    pub fn next(self, place: PreviewAt) -> PreviewAt {
        match (self, place) {
            (PreviewAt::Off, PreviewAt::Off) => PreviewAt::Right,
            (PreviewAt::Off, place) => place,
            _ => PreviewAt::Off,
        }
    }
}

pub fn preview_at(ed: &Editor) -> PreviewAt {
    opt(ed, PREVIEW, BufferId::default(), ViewId::default())
}

fn popup_look(ed: &Editor) -> FloatLook {
    FloatLook {
        gap_px: GAP,
        fill: ed.reg.faces.id(POPUP_FILL_FACE),
        ..rounded_look(ed)
    }
}

pub(crate) fn apply_popup(ed: &mut Editor, view: ViewId) {
    let look = popup_look(ed);
    set_card(ed, view, look);
}

pub(crate) fn popup_fill(ed: &Editor) -> Option<ned_base::FaceId> {
    ed.reg.faces.id(POPUP_FILL_FACE)
}

/// Round inward to keep whole cells within the logical pixel bounds.
pub(crate) fn width_cells(cx: &mut Cx<'_>, frame: FrameId, px: (u32, u32)) -> (usize, usize) {
    let cell = f64::from(ned_core::view::frame::metrics_of(cx, frame).advance());
    let scale = cx
        .editor()
        .frames
        .get(frame)
        .map_or(1.0, |f| f64::from(f.scale.max(0.0)));
    let cells = |n: u32| f64::from(n) * scale / cell;
    let min = cells(px.0).ceil() as usize;
    (min, (cells(px.1).floor() as usize).max(min))
}

/// `Beside` tries right, left, below, then above.
pub(crate) fn doc_surface(
    ed: &mut Editor,
    frame: FrameId,
    origin: ViewId,
    size: (u16, u16),
) -> Option<Surface> {
    let border = ed.reg.faces.id(super::render::PICKER_BORDER_FACE);
    let mut surface = Surface::open(
        ed,
        frame,
        "completion-doc",
        (FloatAnchor::Beside, Z_DOCS, size),
        border,
        None,
    )?;
    set_float(ed, surface.view, |f| f.origin = Some(origin));
    apply_popup(ed, surface.view);
    surface.set_base(popup_fill(ed));
    Some(surface)
}

fn preview_toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let no_picker = || CmdError::user("No picker is open");
    let session = session::of_invocation(cx.editor(), inv).ok_or_else(no_picker)?;
    if session::with_session(cx, session, |cx, s| s.toggle_in_place(cx)) == Some(true) {
        return Ok(());
    }
    match session::session_layout(cx.editor(), session) {
        Some(Layout::Inline | Layout::List) => {
            let previews = session::with_session(cx, session, |cx, s| s.toggle_window_preview(cx))
                .ok_or_else(no_picker)?;
            let ed = cx.editor();
            let prompt_buffer = session::prompt_of(ed, inv)
                .and_then(|id| ed.prompts.get(id))
                .map(|p| p.buffer);
            if previews.is_none()
                && let Some(buffer) = prompt_buffer
            {
                say_after_input(cx, buffer, "Nothing here previews");
            }
        }
        Some(Layout::Float) => {
            let Some(next) = session::toggle_preview(cx.editor(), session) else {
                if let Some(buffer) = session::prompt_of(cx.editor(), inv)
                    .and_then(|id| cx.editor().prompts.get(id))
                    .map(|p| p.buffer)
                {
                    say_after_input(cx, buffer, "Nothing here previews");
                }
                return Ok(());
            };
            // The card chooses its preview pane when it opens.
            session::with_session(cx, session, |cx, s| s.reopen(cx));
            cx.editor().message(format!("Preview {}", next.name()));
        }
        Some(Layout::Picker) | None => {
            cx.editor()
                .message("A spec's picker keeps its preview right of the list");
        }
    }
    Ok(())
}

const NOTE_NAMESPACE: &str = "complete.prompt-note";

#[derive(Default)]
struct PromptNote(Option<(BufferId, TimerId)>);

/// An echo message would replace the prompt line and hide the input and candidates.
fn say_after_input(cx: &mut Cx<'_>, buffer: BufferId, note: &str) {
    let due = cx.services().clock.now() + MESSAGE_TIMEOUT;
    let ed = cx.editor();
    clear_note(ed);
    let ns = namespace(ed, NOTE_NAMESPACE);
    let face = ed.reg.faces.id(PLACEHOLDER_FACE);
    ed.flush(buffer);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let end = b.text().len();
    let said = Decoration {
        range: end..end,
        kind: DecorKind::Inline {
            text: StyledText::plain(&format!(" [{note}]"), face),
            side: Side::After,
            cursor: CursorRel::BeforeText,
        },
        // Right after the input: before the label's placeholder (-1) and the `inline` candidates (0).
        priority: -2,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Right, Gravity::Right),
        evaporate: false,
        data: None,
    };
    b.derived().decor.replace(ns, None, vec![said]);
    let clear = Callback::Rust(Rc::new(|cx: &mut Cx<'_>, _: &[Value]| {
        clear_note(cx.editor());
        Ok(Value::Nil)
    }));
    let timer = ed.timers.add(due, None, clear);
    ed.ext.get_or_default::<PromptNote>().0 = Some((buffer, timer));
}

fn before_command(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    clear_note(cx.editor());
    Ok(Value::Nil)
}

fn clear_note(ed: &mut Editor) {
    let Some((buffer, timer)) = ed.ext.get_or_default::<PromptNote>().0.take() else {
        return;
    };
    ed.timers.cancel(timer);
    let ns = namespace(ed, NOTE_NAMESPACE);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, Vec::new());
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::at(
        StaticPlace::States(&["picker"]),
        "picker.preview_toggle",
        "In a picker (such as `\\[buffer.switch]`): show the preview right of the card's list, or in the window in the `inline` and `list` layouts, or hide it.",
        Handler::Sync(preview_toggle),
    ))?;
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::CommandPre,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(before_command)),
        owner: reg.unit(),
    });
    let placeholder = FaceSpec {
        inherit: smallvec![ned_core::face::ensure_face(reg.editor(), "shadow")],
        ..FaceSpec::default()
    };
    reg.face(PLACEHOLDER_FACE, placeholder);
    let tag = FaceSpec {
        inherit: smallvec![
            ned_core::face::ensure_face(reg.editor(), PLACEHOLDER_FACE),
            ned_core::face::ensure_face(reg.editor(), ned_core::face::VARIABLE_PITCH_FACE),
        ],
        height: Some(Height::Relative(TAG_HEIGHT)),
        ..FaceSpec::default()
    };
    reg.face(TAG_FACE, tag);
    let chip = FaceSpec {
        inherit: smallvec![ned_core::face::ensure_face(reg.editor(), PLACEHOLDER_FACE)],
        bg: Some(ColorRef::Palette(Arc::from("bg2"))),
        ..FaceSpec::default()
    };
    reg.face(CHIP_FACE, chip);
    let rule = FaceSpec {
        overline: Some(ColorRef::Palette(Arc::from("bg3"))),
        ..FaceSpec::default()
    };
    reg.face(LIST_RULE_FACE, rule);
    Ok(())
}
