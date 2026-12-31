// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_base::ViewId;
use ned_core::command::Choice;
use ned_core::editor::Editor;
use ned_core::help::{HelpKind, HelpTarget, keyed_summary};
use ned_core::keymap::describe::KeyNames;
use ned_core::keymap::{Keymap, places};
use ned_core::mode::ModeKind;
use ned_core::mode::activate::active_minors;
use ned_core::option::def::live;
use ned_core::option::store;
use ned_core::prompt::annotation::{Field, cells, cut};
use ned_core::redisplay::modeline::{Indicator, feature_lighter, feature_names, indicators};
use ned_display::{Rgba, Style, StyleFlags};

use super::pages::{self, option_value_text};

/// The list is built before layout knows the window width. Reserve room for documentation.
const VALUE_CELLS: usize = 24;
const LIGHTER_CELLS: usize = 20;

pub(super) fn hex(color: Rgba) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn fields(padded: &[(&str, usize)], doc: &str) -> Arc<[Field]> {
    padded
        .iter()
        .filter(|(_, width)| *width > 0)
        .map(|&(text, width)| Field::value(text, width))
        .chain([Field::doc(doc)])
        .collect()
}

fn choice(name: Arc<str>, annotation: Arc<[Field]>, kind: HelpKind) -> Choice {
    let page = HelpTarget::new(kind, Arc::clone(&name));
    Choice::new(name, annotation).with_help(page)
}

pub(super) fn options(ed: &Editor, view: ViewId) -> Vec<Choice> {
    let mut keys = pages::key_names(ed, Some(view));
    let mut rows: Vec<(Arc<str>, String, String)> = ed
        .reg
        .options
        .iter()
        .filter(|(id, _)| live(ed, *id).is_some())
        .map(|(id, def)| {
            let value = option_value_text(def, &store::value(ed, id, None, Some(view)));
            (
                Arc::clone(&def.name),
                cut(&value, VALUE_CELLS),
                keyed_summary(&mut keys, &def.doc),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows.dedup_by(|a, b| a.0 == b.0);
    let width = rows.iter().map(|(_, value, _)| cells(value)).max().unwrap_or(0);
    rows.into_iter()
        .map(|(name, value, doc)| choice(name, fields(&[(&value, width)], &doc), HelpKind::Option))
        .collect()
}

pub(super) fn faces(ed: &mut Editor) -> Vec<Choice> {
    looks(ed)
        .into_iter()
        .map(|(name, look)| choice(name, Arc::from([Field::value(look, 0)]), HelpKind::Face))
        .collect()
}

fn looks(ed: &mut Editor) -> Vec<(Arc<str>, String)> {
    let faces = &ed.reg.faces;
    let named: Vec<_> = faces
        .iter()
        .filter_map(|(id, _)| faces.name_of(id).map(|name| (id, Arc::clone(name))))
        .collect();
    let mut looks: Vec<(Arc<str>, String)> = named
        .into_iter()
        .map(|(id, name)| {
            let look = ned_core::face::face_style(ed, id).map_or_else(String::new, |(style, _)| look(&style));
            (name, look)
        })
        .collect();
    looks.sort_by(|a, b| a.0.cmp(&b.0));
    looks
}

fn look(style: &Style) -> String {
    let mut parts = vec![match style.bg {
        Some(bg) => format!("{} on {}", hex(style.fg), hex(bg)),
        None => hex(style.fg),
    }];
    if style.weight != 400 {
        let weight =
            weight_name(style.weight).map_or_else(|| format!("weight {}", style.weight), str::to_owned);
        parts.push(weight);
    }
    if style.italic {
        parts.push("italic".to_owned());
    }
    if style.underline.is_some() {
        parts.push("underlined".to_owned());
    }
    if let Some(pill) = style.pill {
        let shape = if style.flags.contains(StyleFlags::BLOCK) {
            "block"
        } else {
            "pill"
        };
        parts.push(format!("a {shape} of {}", hex(pill)));
    }
    parts.join(", ")
}

fn weight_name(weight: u16) -> Option<&'static str> {
    Some(match weight {
        100 => "thin",
        200 => "extra-light",
        300 => "light",
        400 => "normal",
        500 => "medium",
        600 => "semibold",
        700 => "bold",
        800 => "extra-bold",
        900 => "black",
        _ => return None,
    })
}

pub(super) fn keymaps(ed: &Editor, keys: &mut KeyNames<'_>) -> Vec<Choice> {
    keymap_docs(ed, keys)
        .into_iter()
        .map(|(name, doc)| choice(name, Arc::from([Field::doc(doc)]), HelpKind::Keymap))
        .collect()
}

pub(super) fn keymap_docs(ed: &Editor, keys: &mut KeyNames<'_>) -> Vec<(Arc<str>, String)> {
    let mut docs: Vec<(Arc<str>, String)> = places::public(ed)
        .map(|(_, map)| {
            // A description is one line, and its "C-. " would end a sentence.
            let text = match places::description(&map.name) {
                Some(text) => text.to_owned(),
                None => keyed_summary(keys, keymap_doc(ed, map)),
            };
            (Arc::clone(&map.name), text)
        })
        .collect();
    docs.sort_by(|a, b| a.0.cmp(&b.0));
    docs
}

/// What a place says about itself, else its mode. A bare word is only a title for the key hints.
pub(super) fn keymap_doc<'a>(ed: &'a Editor, map: &'a Keymap) -> &'a str {
    let title = places::description(&map.name).is_some() && !map.doc.contains(' ');
    if !map.doc.is_empty() && !title {
        return &map.doc;
    }
    let modes = &ed.reg.modes;
    modes
        .id(&map.name)
        .and_then(|id| modes.get(id))
        .filter(|mode| mode.keymap == map.id)
        .map_or("", |mode| &mode.doc)
}

struct Minor {
    name: Arc<str>,
    on: bool,
    global: bool,
    lighter: String,
    doc: String,
}

/// Treat a feature as a local mode while its lighter is visible.
pub(super) fn minor_modes(ed: &Editor, view: ViewId) -> Vec<Choice> {
    let active = ed
        .views
        .get(view)
        .map(|v| active_minors(ed, v.buffer))
        .unwrap_or_default();
    let modes = &ed.reg.modes;
    let mut keys = pages::key_names(ed, Some(view));
    let mut minors: Vec<Minor> = modes
        .iter()
        .filter(|(id, def)| !def.is_major() && modes.id(&def.name) == Some(*id))
        .map(|(id, def)| Minor {
            name: Arc::clone(&def.name),
            on: active.contains(&id),
            global: def.kind == (ModeKind::Minor { global: true }),
            lighter: cut(def.lighter.as_deref().map_or("", str::trim), LIGHTER_CELLS),
            doc: keyed_summary(&mut keys, &def.doc),
        })
        .collect();
    let shown = indicators(ed, view);
    for def in feature_names(ed)
        .into_iter()
        .filter_map(|name| feature_lighter(ed, name))
    {
        let lighter = shown
            .iter()
            .find(|(indicator, _)| *indicator == Indicator::Feature(def.name))
            .map(|(_, lighter)| lighter.trim());
        minors.push(Minor {
            name: Arc::from(def.name),
            on: lighter.is_some(),
            global: false,
            lighter: cut(lighter.unwrap_or_default(), LIGHTER_CELLS),
            doc: keyed_summary(&mut keys, def.doc),
        });
    }
    minors.sort_by(|a, b| a.name.cmp(&b.name));
    minors.dedup_by(|a, b| a.name == b.name);
    let width = minors.iter().map(|m| cells(&m.lighter)).max().unwrap_or(0);
    minors
        .into_iter()
        .map(|m| {
            let state = if m.on { "On" } else { "Off" };
            let scope = if m.global { "Global" } else { "Local" };
            let annotation = fields(&[(state, 3), (scope, 6), (&m.lighter, width)], &m.doc);
            choice(m.name, annotation, HelpKind::MinorMode)
        })
        .collect()
}
