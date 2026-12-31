// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Virtual separators for mixed-case identifiers in programming buffers.

use std::rc::Rc;
use std::sync::Arc;

use crate::motion::next_cluster;
use ned_base::{BufferId, Pos, SubId, ViewId};
use ned_core::command::{Args, CommandDef, Handler, Invocation};
use ned_core::decor::lines::{LineLook, LineLookSlot, LineSight};
use ned_core::event::EventKind;
use ned_core::event::bus::{Scope, Subscription};
use ned_core::mode::def::derived_p;
use ned_core::option::{OptScope, OptValue, SetRequest, Source, opt, store};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{CmdError, CmdResult, Cx, Editor};
use ned_lang::syntax::CharCursor;
use ned_text::Gravity;
use ned_text::decor::{CursorRel, DecorKind, DecorScope, Decoration, Side, StyledText};

ned_core::option_enum! {
    /// How word commands and the display treat the humps of mixed-case identifiers.
    pub enum Subwords {
        /// No hump stops and no underscores; the word style alone sets the word boundaries.
        Off = "off",
        /// Show virtual underscores in programming buffers; no hump stops.
        Visual = "visual",
        /// Add a word boundary at each hump, with no underscores shown.
        Motion = "motion",
        /// Add a word boundary at each hump and show the virtual underscores.
        On = "on",
    }
}

impl Subwords {
    pub(crate) fn stops_at_humps(self) -> bool {
        matches!(self, Subwords::Motion | Subwords::On)
    }

    fn shows_underscores(self) -> bool {
        matches!(self, Subwords::Visual | Subwords::On)
    }

    /// Toggle motion without changing the display.
    fn toggled(self) -> Subwords {
        match self {
            Subwords::Off => Subwords::Motion,
            Subwords::Motion => Subwords::Off,
            Subwords::Visual => Subwords::On,
            Subwords::On => Subwords::Visual,
        }
    }
}

ned_core::declare_options! {
    /// How word commands and the display treat the humps of mixed-case identifiers such as `fooBar`.
    /// `motion` adds a word boundary at each hump for word motions and word edits, `visual` shows a
    /// virtual underscore before each hump in programming buffers, `on` does both and `off` neither.
    /// The `whitespace` word style ignores hump boundaries.
    pub SUBWORDS: Subwords = "editing.subwords", default Subwords::Off, scopes GLOBAL, flags PERSIST,
        example Subwords::Visual, apply apply_subwords;
}

/// Line limit in bytes.
pub const GLASSES_LINE_LIMIT: usize = 64 * 1024;

const CODE_MODE: &str = "code";

const SEPARATOR: &str = "_";

/// A capital starts a hump after a lowercase letter or numeric character, or between a capital
/// and a lowercase letter (the `S` in `HTTPServer`). The characters are the bases of graphemes.
pub(crate) fn hump(left: char, right: char, after: impl FnOnce() -> Option<char>) -> bool {
    right.is_uppercase()
        && (left.is_lowercase()
            || left.is_numeric()
            || (left.is_uppercase() && after().is_some_and(char::is_lowercase)))
}

fn separators(text: &ned_text::Text, range: std::ops::Range<Pos>, mut emit: impl FnMut(Pos)) {
    if range.len() > GLASSES_LINE_LIMIT {
        return;
    }
    let chars = CharCursor::new(text);
    let mut at = range.start;
    let mut previous = None;
    while at < range.end {
        let Some(here) = chars.at(at) else { break };
        let next = next_cluster(&chars, at);
        if previous.is_some_and(|left| hump(left, here, || chars.at(next))) {
            emit(at);
        }
        previous = Some(here);
        at = next;
    }
}

#[derive(Debug)]
pub struct Glasses;

impl LineLook for Glasses {
    fn epoch(&self) -> u64 {
        0
    }

    fn line(&self, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration)) {
        separators(sight.text, sight.text.line_range(line), |at| {
            f(Decoration {
                range: at..at,
                kind: DecorKind::Inline {
                    text: StyledText::plain(SEPARATOR, None),
                    side: Side::Before,
                    cursor: CursorRel::AfterText,
                },
                priority: 0,
                scope: DecorScope::Buffer,
                gravity: (Gravity::Right, Gravity::Right),
                evaporate: false,
                data: None,
            });
        });
    }
}

/// Pointer identity distinguishes the glasses from a buffer's own look.
struct Shared(Arc<dyn LineLook>);

impl Default for Shared {
    fn default() -> Self {
        Shared(Arc::new(Glasses))
    }
}

fn wants_glasses(ed: &Editor, buffer: BufferId) -> bool {
    let Some(b) = ed.buffers.get(buffer) else {
        return false;
    };
    let code = ed.reg.modes.id(CODE_MODE);
    opt(ed, SUBWORDS, buffer, ViewId::default()).shows_underscores()
        && code.is_some_and(|code| derived_p(&ed.reg.modes, b.major, code))
}

/// Leave a buffer's own look in place even when virtual underscores are enabled.
fn refresh(ed: &mut Editor, buffer: BufferId) {
    let wanted = wants_glasses(ed, buffer);
    let look = Arc::clone(&ed.ext.get_or_default::<Shared>().0);
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let ours = b
        .ext
        .get::<LineLookSlot>()
        .map(|slot| Arc::ptr_eq(&slot.0, &look));
    match (wanted, ours) {
        (true, None) => {
            b.ext.insert(LineLookSlot(look));
        }
        (false, Some(true)) => {
            b.ext.remove::<LineLookSlot>();
        }
        _ => {}
    }
}

fn apply_subwords(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let buffers: Vec<BufferId> = ed.buffers.iter().map(|(id, _)| id).collect();
    for buffer in buffers {
        refresh(ed, buffer);
    }
    Ok(Value::Nil)
}

fn toggle(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let option = ed
        .reg
        .options
        .id(SUBWORDS.name)
        .ok_or_else(|| CmdError::user("Subwords are not defined"))?;
    let value = opt(ed, SUBWORDS, inv.buffer, inv.view).toggled();
    let request = SetRequest {
        option,
        scope: OptScope::Global,
        value: Some(value.to_value()),
        source: Source::Session,
    };
    store::set_now(cx, request).map_err(|err| CmdError::user(err.to_string()))?;
    cx.editor().message(format!("Subwords {}", value.name()));
    Ok(())
}

fn mode_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(buffer))) = args.first() {
        refresh(cx.editor(), *buffer);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "edit.subwords_toggle",
        "Turn the extra word boundary at each identifier hump on or off; the virtual underscores stay as they are, and the whitespace word style ignores humps.",
        Handler::Sync(toggle),
    ))?;
    let owner = reg.unit();
    reg.on(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferModeChanged,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(mode_changed)),
        owner,
    });
    Ok(())
}
