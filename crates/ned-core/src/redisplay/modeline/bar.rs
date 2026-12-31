// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Narrow frames drop whole items from the end of the right group.

use super::*;
use crate::buffer::Role;
use crate::decor::icon::{Icon, buffer_icon};
use crate::files::visit::abbreviate_dir;
use crate::modal::{initial, state as modal_state};

const LEFT: &[&[&str]] = &[
    &["modal"],
    &["icon", "path", "file"],
    &["position"],
    &["blob"],
    &["tabs"],
];

pub(super) const AGENT_DOTS: &str = "agent-dots";

const RIGHT: &[&[&str]] = &[
    &["major"],
    &["minors"],
    &["tooling"],
    &["encoding"],
    &["branch"],
    &["lsp"],
    &["agents"],
    &["remote"],
];

/// The bar's `LINE:COL` shows the primary head's 1-based line and 0-based display column.
pub(super) fn position_text((line, col): (u32, u32)) -> String {
    format!("{}:{col}", line.saturating_add(1))
}

pub(super) fn marked_position_text(label: &str, at: (u32, u32)) -> String {
    format!("{label} {}", position_text(at))
}

pub fn icon_text(ed: &Editor, icon: Icon) -> Option<String> {
    if opt(ed, ICONS, BufferId::default(), ViewId::default()) {
        Some(icon.glyph.to_string())
    } else {
        (!icon.fallback.is_empty()).then(|| icon.fallback.to_owned())
    }
}

fn names(name: &str) -> bool {
    name == AGENT_DOTS || LEFT.iter().chain(RIGHT).any(|item| item.contains(&name))
}

/// Return the bits and each item's end index.
pub(super) fn group(
    items: Vec<Vec<Part>>,
    base: &SmallVec<[FaceId; 6]>,
    left: bool,
) -> (Vec<Bit>, Vec<usize>) {
    if items.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let (mut bits, mut ends) = (Vec::new(), Vec::new());
    if left {
        bits.push(text_bit(" ", base, &[], None));
    }
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            bits.push(text_bit("  ", base, &[], None));
        }
        put_parts(&mut bits, &item, base, None);
        ends.push(bits.len());
    }
    if !left {
        bits.push(text_bit(" ", base, &[], None));
    }
    (bits, ends)
}

/// Shorten the directory first, including the project name in its separate target.
pub(super) fn directory(left: &[Bit], targets: &[Target]) -> Option<std::ops::Range<usize>> {
    let of_dir = |bit: &Bit| {
        seg_of(bit)
            .and_then(|i| targets.get(usize::from(i)))
            .is_some_and(|t| matches!(t, Target::Segment(name) if &**name == "path" || &**name == "project"))
    };
    let start = left.iter().position(of_dir)?;
    let end = left.iter().rposition(of_dir)? + 1;
    Some(start..end)
}

/// Only insert and special can be redundant. Other states, including a terminal's copy state,
/// tell the user where the next key goes.
pub(super) fn state_letter(ed: &Editor, buffer: &Buffer, view: ViewId) -> Option<(char, FaceId)> {
    let state = ed.reg.states.get(buffer.modal.state)?;
    let letter = state.indicator?;
    let show = match opt(ed, SHOW_STATE, buffer.id, view) {
        StateVisibility::Always => true,
        StateVisibility::Never => false,
        StateVisibility::Auto => {
            !matches!(&*state.name, modal_state::INSERT | modal_state::SPECIAL)
                || ed.ext.get::<ModeLines>()?.normal_available(ed)
        }
    };
    show.then_some(letter)
}

#[derive(Default)]
pub(super) struct StateCheck<T>(Cell<Option<(T, bool)>>);

impl<T: Copy + Eq> StateCheck<T> {
    fn at(&self, inputs: T, check: impl FnOnce() -> bool) -> bool {
        if let Some((at, found)) = self.0.get()
            && at == inputs
        {
            return found;
        }
        let found = check();
        self.0.set(Some((inputs, found)));
        found
    }
}

impl ModeLines {
    /// Recheck the keymaps only when the registry changes. A state transition advances the route
    /// epoch, but creating or killing a background buffer can change the answer without a transition.
    fn normal_available(&self, ed: &Editor) -> bool {
        let Some(normal) = ed.reg.states.id(modal_state::NORMAL) else {
            return false;
        };
        let registry = (
            ed.bindings_generation(),
            ed.reg.modes.changes().get(),
            ed.reg.states.changes().get(),
        );
        if self
            .normal_configured
            .at(registry, || initial::normal_configured(ed, normal))
        {
            return true;
        }
        let buffers = (ed.route().load(), ed.buffers.creation_count(), ed.buffers.len());
        self.normal_in_use.at(buffers, || {
            ed.buffers.iter().any(|(_, b)| b.modal.state == normal)
        })
    }
}

impl Segments<'_> {
    /// Unlisted Lua segments join the right group in name order.
    pub(super) fn bar_sides(&self) -> (Vec<Vec<Part>>, Vec<Vec<Part>>) {
        let item = |names: &[&str]| -> Option<Vec<Part>> {
            let parts: Vec<Part> = names
                .iter()
                .filter_map(|name| self.tagged(&Arc::from(*name)))
                .collect();
            (!parts.is_empty()).then_some(parts)
        };
        let left = LEFT.iter().filter_map(|names| item(names)).collect();
        let mut right: Vec<Vec<Part>> = RIGHT.iter().filter_map(|names| item(names)).collect();
        let lua = self
            .ed
            .ext
            .get::<ModeLines>()
            .into_iter()
            .flat_map(|s| s.lua.keys());
        right.extend(
            lua.filter(|name| !names(name))
                .filter_map(|name| self.tagged(name).map(|part| vec![part])),
        );
        (left, right)
    }

    fn inner_segment(&self, name: &str, parts: Vec<Part>) -> Vec<Part> {
        let Some(i) = self.target(Target::Segment(Arc::from(name))) else {
            return parts;
        };
        let lit = pointer::segment_takes_presses(self.ed, name);
        vec![Part::Seg(i, self.lit_if_hovered(i, lit, parts))]
    }

    pub(super) fn icon(&self, icon: Icon) -> Option<Part> {
        opt(self.ed, ICONS, self.buffer.id, self.view.id)
            .then(|| Part::Text(Span::new(format!("{} ", icon.glyph), &[self.roles.icon])))
    }

    pub(super) fn state(&self) -> Option<Vec<Part>> {
        let note = self.reported.note.as_deref();
        let Some((letter, face)) = self.reported.letter else {
            return Some(vec![Part::Text(Span::new(note?, &[self.roles.text]))]);
        };
        let label = match note {
            Some(note) => format!("{letter} {note}"),
            None => letter.to_string(),
        };
        let mark = match opt(self.ed, STATE_STYLE, self.buffer.id, self.view.id) {
            StateShown::Letter => {
                let span = Span::new(label, &[face, self.roles.regular]);
                return Some(vec![Part::Text(span)]);
            }
            StateShown::Block => self.roles.state,
            StateShown::Pill => self.roles.state_pill,
            StateShown::None => return None,
        };
        let span = Span::new(format!(" {label} "), &[mark, face, self.roles.regular]);
        Some(vec![Part::Text(span)])
    }

    pub(super) fn file_type_icon(&self) -> Option<Vec<Part>> {
        self.icon(buffer_icon(self.buffer)).map(|part| vec![part])
    }

    /// Omit a tool's kind if the major mode or title already identifies it.
    pub(super) fn path(&self) -> Option<Vec<Part>> {
        let r = self.roles;
        let props = &self.buffer.props;
        let Some(file) = &self.buffer.file else {
            let shown = props.role == Role::Tool && props.kind != *self.buffer.name() && !self.shows_major();
            let kind = Part::Text(Span::new(format!("{}  ", props.kind), &[r.kind]));
            return shown.then(|| vec![kind]);
        };
        let mut parts = Vec::new();
        let dir = file.path.parent().unwrap_or(&file.path);
        let text = |text: String| Part::Text(Span::new(text, &[r.directory]));
        match opt(self.ed, PATH, self.buffer.id, self.view.id) {
            PathShown::Name => {}
            PathShown::Full => parts.push(text(abbreviate_dir(dir))),
            PathShown::Project => {
                let root = crate::project::root::lookup(self.ed, &self.buffer.dir);
                let expanded = crate::project::root::expanded(self.ed, dir);
                match root.and_then(|root| Some((root, ned_platform::path::below(&expanded, &root.dir)?))) {
                    Some((root, below)) => {
                        let name = format!("{}/", root.name);
                        let project = vec![Part::Text(Span::new(name, &[r.muted, r.project]))];
                        parts.extend(self.inner_segment("project", project));
                        if !below.as_os_str().is_empty() {
                            parts.push(text(below_project(&below)));
                        }
                    }
                    None => parts.push(text(abbreviate_dir(dir))),
                }
            }
        }
        (!parts.is_empty()).then_some(parts)
    }

    pub(super) fn bar_encoding(&self) -> Option<Vec<Part>> {
        if !self.shows_encoding() {
            return None;
        }
        let text = |text: &str| Part::Text(Span::new(text, &[self.roles.encoding]));
        if is_raw(self.buffer) {
            return Some(vec![Part::Text(Span::new(
                crate::files::encoding::BINARY,
                &[self.roles.warn],
            ))]);
        }
        let meta = self.buffer.meta();
        let encoding = crate::files::encoding::short_label(meta.encoding, meta.bom);
        let eol = crate::files::encoding::eol_label(meta.eol);
        let mut parts = vec![text(&encoding), text("/")];
        parts.extend(self.inner_segment("eol", vec![text(eol)]));
        Some(parts)
    }

    pub(super) fn shows_encoding(&self) -> bool {
        if !saves_to_file(self.buffer) {
            return false;
        }
        match opt(self.ed, ENCODING, self.buffer.id, self.view.id) {
            EncodingShown::Always => true,
            EncodingShown::Never => false,
            EncodingShown::Unusual => {
                let meta = self.buffer.meta();
                is_raw(self.buffer)
                    || meta.encoding != encoding_rs::UTF_8
                    || meta.bom
                    || meta.eol != ned_text::Eol::Lf
            }
        }
    }
}

/// Include scratch and unsaved buffers because `file.write` can save them.
fn saves_to_file(buffer: &Buffer) -> bool {
    buffer.file.is_some() || matches!(buffer.props.role, Role::File | Role::Scratch)
}

fn below_project(below: &std::path::Path) -> String {
    format!("{}/", ned_platform::path::shown(below))
}
