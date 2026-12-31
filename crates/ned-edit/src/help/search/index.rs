// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build the help index in the invoking window's binding context.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use ned_base::ViewId;
use ned_core::AsyncCx;
use ned_core::buffer::lifecycle::PLAIN;
use ned_core::cx::ReadCx;
use ned_core::editor::Editor;
use ned_core::help::{
    HelpKind, SEARCH_KINDS, SearchEntry, SearchIndex, StartSection, keyed_summary, summary,
};
use ned_core::keymap::describe;
use ned_core::keymap::layer::{LayerKind, LayerWhen};
use ned_core::mode::def::derived_p;
use ned_core::option::def::{live, option_label};

use super::{at_point, guides, lua_api};
use crate::help::pages;
use crate::help::{annotate, guide};

/// Rows shown before “more” in the mode keys and recent pages sections.
const MODE_KEYS: usize = 12;
const RECENT: usize = 8;

const AT_POINT: &str = "At point";
const MODE_KEYS_TITLE: &str = "Keys of this mode";
const RECENT_TITLE: &str = "Recent";
const GUIDES: &str = "Guides";
const OTHER_KEYS: &str = "Other keys";

/// `mode` counts the leading mode keys. `first` maps commands to their preferred keys.
#[derive(Default)]
struct Keys {
    entries: Vec<SearchEntry>,
    first: HashMap<Arc<str>, Arc<str>>,
    mode: usize,
}

fn keys(
    ed: &Editor,
    named: &mut describe::KeyNames<'_>,
    view: ViewId,
    docs: &HashMap<Arc<str>, Arc<str>>,
) -> Keys {
    let major = ed
        .views
        .get(view)
        .and_then(|v| ed.buffers.get(v.buffer))
        .map(|b| b.major);
    // Include state layers such as a terminal's copy and char states with its mode keys.
    let of_mode = |kind: LayerKind| match kind {
        LayerKind::Major(_) => true,
        LayerKind::Registered(i) => ed.reg.layers.get(i).is_some_and(|def| match def.when {
            LayerWhen::State(_) => true,
            LayerWhen::MajorState(m, _) => major == Some(m),
            LayerWhen::Mode(m) => major.is_some_and(|major| derived_p(&ed.reg.modes, major, m)),
            LayerWhen::Always | LayerWhen::When(_) => false,
        }),
        _ => false,
    };
    let mut first = HashMap::new();
    let (mut mode, mut other) = (Vec::new(), Vec::new());
    for (id, def) in ed.reg.commands.iter() {
        let Some(doc) = docs.get(&def.name) else { continue };
        let placements = named.placements(id);
        if let Some(key) = describe::Placement::preferred(&placements) {
            first.insert(Arc::clone(&def.name), Arc::from(key.to_string()));
        }
        for place in placements {
            let key = place.keys.to_string();
            let order = (
                std::cmp::Reverse(place.layer.priority),
                place.keys.keys().len(),
                key.clone(),
            );
            let row = SearchEntry::new(HelpKind::Key, key, &**doc).with_runs(Arc::clone(&def.name));
            if of_mode(place.layer.kind) {
                mode.push((order, row));
            } else {
                other.push((order, row));
            }
        }
    }
    mode.sort_by(|a, b| a.0.cmp(&b.0));
    other.sort_by(|a, b| a.0.cmp(&b.0));
    let mode_count = mode.len();
    let entries = mode
        .into_iter()
        .map(|(_, key)| (key, MODE_KEYS_TITLE))
        .chain(other.into_iter().map(|(_, key)| (key, OTHER_KEYS)))
        .map(|(key, title)| {
            if mode_count > 0 {
                key.with_section(title)
            } else {
                key
            }
        })
        .collect();
    Keys {
        entries,
        first,
        mode: mode_count,
    }
}

fn summaries(ed: &Editor, keys: &mut describe::KeyNames<'_>) -> HashMap<Arc<str>, Arc<str>> {
    ed.reg
        .commands
        .iter()
        .filter(|(_, def)| def.offered())
        .map(|(_, def)| (Arc::clone(&def.name), Arc::from(keyed_summary(keys, &def.doc))))
        .collect()
}

fn commands(first: &HashMap<Arc<str>, Arc<str>>, docs: &HashMap<Arc<str>, Arc<str>>) -> Vec<SearchEntry> {
    let mut out: Vec<SearchEntry> = docs
        .iter()
        .map(|(name, doc)| {
            let entry = SearchEntry::new(HelpKind::Command, Arc::clone(name), Arc::clone(doc));
            match first.get(name) {
                Some(key) => entry.with_key(Arc::clone(key)),
                None => entry,
            }
        })
        .collect();
    by_name(&mut out);
    out
}

fn options(ed: &Editor, keys: &mut describe::KeyNames<'_>) -> Vec<SearchEntry> {
    let mut out: Vec<SearchEntry> = ed
        .reg
        .options
        .iter()
        .filter(|(id, _)| live(ed, *id).is_some())
        .map(|(_, def)| {
            SearchEntry::new(
                HelpKind::Option,
                Arc::clone(&def.name),
                keyed_summary(keys, &def.doc),
            )
            .with_body(option_label(&def.name))
        })
        .collect();
    by_name(&mut out);
    out
}

pub(crate) fn face_looks(ed: &mut Editor) -> HashMap<Arc<str>, Arc<str>> {
    annotate::faces(ed)
        .into_iter()
        .filter_map(|face| Some((face.name, Arc::clone(&face.annotation.first()?.text))))
        .collect()
}

fn faces(ed: &Editor, looks: &HashMap<Arc<str>, Arc<str>>) -> Vec<SearchEntry> {
    let faces = &ed.reg.faces;
    let mut out: Vec<SearchEntry> = faces
        .iter()
        .filter_map(|(id, _)| faces.name_of(id))
        .map(|name| {
            let look = looks.get(name).filter(|look| !look.is_empty());
            let doc = look.map_or_else(|| Arc::from("A face."), Arc::clone);
            SearchEntry::new(HelpKind::Face, Arc::clone(name), doc)
        })
        .collect();
    by_name(&mut out);
    out
}

fn modes(ed: &Editor, keys: &mut describe::KeyNames<'_>) -> Vec<SearchEntry> {
    let modes = &ed.reg.modes;
    let mut out: Vec<SearchEntry> = modes
        .iter()
        // `plain` is the modes' internal root, never shown.
        .filter(|(id, def)| modes.id(&def.name) == Some(*id) && *id != PLAIN)
        .map(|(_, def)| {
            let what = if def.is_major() { "major" } else { "minor" };
            let doc = keyed_summary(keys, &def.doc);
            let doc = if doc.is_empty() {
                format!("A {what} mode.")
            } else {
                doc
            };
            SearchEntry::new(HelpKind::Mode, Arc::clone(&def.name), doc)
        })
        .collect();
    by_name(&mut out);
    out
}

fn functions() -> Vec<SearchEntry> {
    lua_api::functions()
        .iter()
        .map(|f| SearchEntry::new(HelpKind::Function, f.name.as_str(), summary(&f.doc)))
        .collect()
}

/// Index command names in guides independently of the current key bindings.
fn unmarked(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\\[").into_iter().chain(rest.find("\\<")).min() {
        let close = if rest[at..].starts_with("\\[") { ']' } else { '>' };
        let Some(len) = rest[at + 2..].find(close) else {
            break;
        };
        out.push_str(&rest[..at]);
        if close == ']' {
            out.push_str(&rest[at + 2..at + 2 + len]);
        }
        rest = &rest[at + 3 + len..];
    }
    out.push_str(rest);
    out
}

fn guide_entries() -> Vec<SearchEntry> {
    guide::PAGES
        .iter()
        .filter(|p| p.listed())
        .map(|p| {
            let text = unmarked(&guide::shown_text(p));
            let doc = guides::library()
                .paragraphs
                .iter()
                .find(|para| para.page.name == p.name)
                .map_or_else(String::new, |para| summary(&para.text));
            SearchEntry::new(HelpKind::Guide, p.title, doc).with_body(text)
        })
        .collect()
}

fn examples() -> Vec<SearchEntry> {
    guides::library()
        .snippets
        .all()
        .iter()
        .map(|s| {
            let title = guide::page_named(&s.page).map_or("", |p| p.title);
            let place = if s.section.is_empty() {
                title.to_owned()
            } else {
                format!("{title} › {}", s.section)
            };
            SearchEntry::new(HelpKind::Example, guides::snippet_name(s), place).with_body(Arc::clone(&s.code))
        })
        .collect()
}

static FUNCTIONS: LazyLock<Vec<SearchEntry>> = LazyLock::new(functions);
static GUIDES_INDEX: LazyLock<Vec<SearchEntry>> = LazyLock::new(guide_entries);
static EXAMPLES: LazyLock<Vec<SearchEntry>> = LazyLock::new(examples);

/// Resolve keys per window so cached entries don't retain another window's bindings.
fn with_keys(keys: &mut describe::KeyNames<'_>, entries: &[SearchEntry]) -> Vec<SearchEntry> {
    entries
        .iter()
        .map(|e| {
            let mut e = e.clone();
            if e.doc.contains("\\[") {
                e.doc = Arc::from(keys.substitute(&e.doc).as_ref());
            }
            e
        })
        .collect()
}

fn by_name(entries: &mut Vec<SearchEntry>) {
    entries.sort_by(|a, b| a.target.name.cmp(&b.target.name));
    entries.dedup_by(|a, b| a.target.name == b.target.name);
}

fn titled(title: &str) -> Option<(HelpKind, &str)> {
    let kinds = [
        ("command ", HelpKind::Command),
        ("option ", HelpKind::Option),
        ("face ", HelpKind::Face),
        ("key ", HelpKind::Key),
        ("mode ", HelpKind::Mode),
        ("minor mode ", HelpKind::Mode),
        ("function ", HelpKind::Function),
        ("keymap ", HelpKind::Keymap),
    ];
    if let Some(name) = title.strip_prefix(guide::GUIDE_TITLE) {
        return guide::page_named(name).map(|p| (HelpKind::Guide, p.title));
    }
    kinds
        .iter()
        .find_map(|(prefix, kind)| title.strip_prefix(prefix).map(|name| (*kind, name)))
}

pub(crate) fn build(
    rcx: &ReadCx<'_>,
    core: &AsyncCx,
    view: ViewId,
    first: Option<HelpKind>,
    looks: &HashMap<Arc<str>, Arc<str>>,
) -> SearchIndex {
    let ed = rcx.editor();
    let mut names = describe::KeyNames::live(rcx, core, view);
    let (docs, keys) = if matches!(first, None | Some(HelpKind::Command | HelpKind::Key)) {
        let docs = summaries(ed, &mut names);
        let keys = keys(ed, &mut names, view, &docs);
        (docs, keys)
    } else {
        Default::default()
    };
    let mut entries = Vec::new();
    for kind in SEARCH_KINDS
        .into_iter()
        .filter(|kind| first.is_none_or(|k| k == *kind))
    {
        match kind {
            HelpKind::Command => entries.extend(commands(&keys.first, &docs)),
            HelpKind::Option => entries.extend(options(ed, &mut names)),
            HelpKind::Key => entries.extend(keys.entries.iter().cloned()),
            HelpKind::Face => entries.extend(faces(ed, looks)),
            HelpKind::Mode => entries.extend(modes(ed, &mut names)),
            HelpKind::Function => entries.extend(with_keys(&mut names, &FUNCTIONS)),
            HelpKind::Guide => entries.extend(with_keys(&mut names, &GUIDES_INDEX)),
            HelpKind::Example => entries.extend(EXAMPLES.iter().cloned()),
            HelpKind::Keymap => entries.extend(
                annotate::keymap_docs(ed, &mut names)
                    .into_iter()
                    .map(|(name, doc)| SearchEntry::new(kind, name, doc)),
            ),
            HelpKind::MinorMode | HelpKind::Package | HelpKind::Symbol => {}
        }
    }
    if first.is_some() {
        return SearchIndex {
            entries,
            start: Vec::new(),
            first,
        };
    }
    let find = |kind: Option<HelpKind>, name: &str| {
        entries
            .iter()
            .filter(|e| kind.is_none_or(|k| e.target.kind == k) && *e.target.name == *name)
            .cloned()
            .collect::<Vec<_>>()
    };
    let section = |title: &str, entries: Vec<SearchEntry>, shown: usize| StartSection {
        title: Arc::from(title),
        entries,
        shown,
    };
    let mut start = Vec::new();
    if let Some(target) = at_point::name_at(ed, view) {
        let kind = (target.kind == HelpKind::Key).then_some(HelpKind::Key);
        start.push(section(AT_POINT, find(kind, &target.name), usize::MAX));
    }
    let mode = keys.entries[..keys.mode].to_vec();
    start.push(section(MODE_KEYS_TITLE, mode, MODE_KEYS));
    let recent = pages::recent(ed)
        .iter()
        .filter_map(|title| titled(title))
        .flat_map(|(kind, name)| find(Some(kind), name))
        .collect();
    start.push(section(RECENT_TITLE, recent, RECENT));
    let guides = entries
        .iter()
        .filter(|e| e.target.kind == HelpKind::Guide)
        .cloned()
        .collect();
    start.push(section(GUIDES, guides, usize::MAX));
    start.retain(|s| !s.entries.is_empty());
    SearchIndex {
        entries,
        start,
        first,
    }
}
