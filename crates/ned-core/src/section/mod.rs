// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Keyed rendering of generated sections. Builders run without an editor borrow.
//! Only a patch matched to the buffer's section state can reuse items and marks.

pub mod apply;
pub mod build;
pub mod doc;
mod installer;
pub mod keyed;
mod plan;
mod replacement;
pub mod stream;
pub mod visibility;

pub use self::apply::{
    BeforeApply, KeepWindowStarts, RenderMode, RenderReport, SectionState, apply_sections, render,
    render_built, render_doc, render_doc_with, render_doc_with_mode, render_inline, section_at,
};
pub use self::build::{LARGE_BODY_LINES, LARGE_BODY_STUB, SectionSpec, SectionWriter, Stamper};
pub use self::doc::{IdentityTable, Node, Section, SectionDoc, Washer};
pub use self::keyed::{KeyedBlock, SectionPatch, render_keyed};
pub use self::visibility::{Toggled, VisibilitySnapshot};
use crate::decor;
use crate::face::{FaceSpec, Weight, palette_face};
use crate::registry::{RegisterError, Registrar};

pub const HEADING_FACE: &str = "section-heading";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    decor::namespace(reg.editor(), apply::NAMESPACE);
    decor::namespace(reg.editor(), apply::FOLD_NAMESPACE);
    reg.face(
        HEADING_FACE,
        FaceSpec {
            weight: Some(Weight(700)),
            ..palette_face(Some("yellow"), None)
        },
    );
    reg.face(apply::FRINGE_FACE, palette_face(Some("fg-dim"), None));
    Ok(())
}
