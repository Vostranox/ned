// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::sync::Arc;

use ned_base::FaceId;
use ned_display::{Rgba, StyleId, StyleTable};

use crate::editor::Editor;
use crate::face::spec::{ColorRef, FaceSpec, Weight};
use crate::registry::{RegisterError, Registrar};

pub const DEFAULT_FG: Rgba = Rgba::rgb(0xc8, 0xc8, 0xd5);
pub const DEFAULT_BG: Rgba = Rgba::rgb(0x18, 0x18, 0x18);

/// The built-in faces, in registration order (`FaceId(i)` is `StyleId(i)`), with their specs.
pub fn base_faces() -> [(&'static str, FaceSpec); 10] {
    let fg = |c: Rgba| FaceSpec {
        fg: Some(ColorRef::Rgba(c)),
        ..FaceSpec::default()
    };
    let bg = |c: Rgba| FaceSpec {
        bg: Some(ColorRef::Rgba(c)),
        ..FaceSpec::default()
    };
    let fg_dim = Rgba::rgb(0x6b, 0x75, 0x70);
    let yellow = Rgba::rgb(0xf0, 0xca, 0x54);
    [
        (
            "default",
            FaceSpec {
                fg: Some(ColorRef::Rgba(DEFAULT_FG)),
                bg: Some(ColorRef::Rgba(DEFAULT_BG)),
                ..FaceSpec::default()
            },
        ),
        ("mode-line", fg(fg_dim)),
        ("mode-line-buffer-id", fg(DEFAULT_FG)),
        ("region", bg(Rgba::rgb(0x3e, 0x3b, 0x3c))),
        (
            "cursor",
            FaceSpec {
                fg: Some(ColorRef::Rgba(DEFAULT_BG)),
                bg: Some(ColorRef::Rgba(yellow)),
                ..FaceSpec::default()
            },
        ),
        ("line-number", fg(Rgba::rgb(0x52, 0x49, 0x4e))),
        ("line-number-current-line", fg(DEFAULT_FG)),
        (
            "prompt-label",
            FaceSpec {
                fg: Some(ColorRef::Rgba(Rgba::rgb(0x96, 0xa6, 0xc8))),
                weight: Some(Weight(700)),
                ..FaceSpec::default()
            },
        ),
        ("escape-glyph", fg(Rgba::rgb(0x95, 0xa9, 0x9f))),
        ("fringe", fg(DEFAULT_FG)),
    ]
}

pub fn style_of(ed: &Editor, name: &str) -> StyleId {
    ed.reg.faces.id(name).map_or(StyleId::DEFAULT, style_for)
}

pub fn style_for(face: FaceId) -> StyleId {
    crate::face::single(face)
}

/// Single faces come first in the table, followed by stacks realized in this epoch.
pub fn style_table(ed: &mut Editor) -> Arc<StyleTable> {
    crate::face::table(ed)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
