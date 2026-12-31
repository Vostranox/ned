// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A theme replaces a registered face spec except for an unspecified `extend`.
//! User overrides apply on top. Any change starts a new epoch for all views.

pub mod check;
pub mod contrast;
pub mod fringe;
pub mod realize;
pub mod scale;
pub mod spec;
pub mod theme;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ned_base::{BufferId, FaceId, UnitId, ViewId};
use ned_display::{Rgba, Style, StyleId, StyleTable};
use rustc_hash::FxHashMap;

pub use self::realize::{FaceRemap, Realizer};
use self::spec::ClassSlots;
pub use self::spec::{BoxSpec, ColorRef, FaceSpec, Height, Pitch, Slant, Underline, Weight};
pub use self::theme::{DEFAULT_THEME, Theme, ThemeDef, ThemeError, ThemeKind};
use crate::command::def::CmdError;
use crate::cx::Cx;
use crate::editor::Editor;
use crate::ext::Extensions;
use crate::registry::{Defs, RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// The gap between the pills of adjacent rows (a git log's refs and author chips, a revision's
    /// parents), in percent of a row's height: each pill stands half of it short of its row at the top
    /// and at the bottom; 0 lets them touch.
    pub PILL_GAP: u32 = "ui.pill_gap", default u32::from(ned_display::PILL_GAP), scopes GLOBAL,
        flags PERSIST, type crate::option::OptType::Int { min: 0, max: 60 }, example 30,
        apply pill_gap_changed;
}

const MAX_THEME_DEPTH: usize = 8;

#[derive(Debug, Default)]
pub struct Faces {
    slots: FxHashMap<FaceId, ClassSlots>,
    defined: BTreeMap<Arc<str>, (Arc<ThemeDef>, UnitId)>,
    /// Warn only once per shadowed built-in.
    shadowed: BTreeSet<Arc<str>>,
    theme: Option<Theme>,
    overrides: FxHashMap<FaceId, (FaceSpec, UnitId)>,
    /// The styles of the current epoch; `None` after a change.
    realizer: Option<Realizer>,
    epoch: u64,
    changes: u64,
    /// The text scale's steps from 100 % ([`scale`]).
    scale: i32,
}

/// Try progressively shorter dotted names. Skip empty registrations left by old themes
/// or forward references so they cannot hide a shorter definition.
pub fn resolve_dotted(ed: &Editor, name: &str) -> Option<FaceId> {
    let faces = ed.ext.get::<Faces>();
    let mut name = name;
    loop {
        if let Some(id) = ed.reg.faces.id(name).filter(|&id| is_defined(ed, faces, id)) {
            return Some(id);
        }
        name = &name[..name.rfind('.')?];
    }
}

fn is_defined(ed: &Editor, faces: Option<&Faces>, id: FaceId) -> bool {
    let empty = FaceSpec::default();
    let specified = |spec: &FaceSpec| *spec != empty;
    faces.is_some_and(|f| {
        f.overrides.get(&id).is_some_and(|(spec, _)| specified(spec))
            || f.theme.as_ref().and_then(|t| t.spec(id)).is_some_and(specified)
    }) || ed.reg.faces.get(id).is_some_and(specified)
}

fn faces(ed: &mut Editor) -> &mut Faces {
    ed.ext.get_or_default::<Faces>()
}

fn pill_gap_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    invalidate(cx.editor());
    Ok(Value::Nil)
}

pub fn invalidate(ed: &mut Editor) {
    let faces = faces(ed);
    faces.realizer = None;
    faces.changes += 1;
    ed.dirty_mut().all = true;
}

/// Invalidate name lookups even when a theme switch leaves the registry size unchanged.
pub fn changes(ed: &Editor) -> u64 {
    ed.ext.get::<Faces>().map_or(0, |faces| faces.changes)
}

/// Themes can name a face before its package registers a spec.
pub fn ensure_face(ed: &mut Editor, name: &str) -> FaceId {
    if let Some(id) = ed.reg.faces.id(name) {
        return id;
    }
    let id = ed.reg.faces.next_id().unwrap_or(FaceId(u32::MAX));
    // The name is free, so insertion can fail only if the registry has run out of ids.
    let _ = ed.reg.faces.insert(Arc::from(name), FaceSpec::default());
    invalidate(ed);
    id
}

pub fn palette_face(fg: Option<&str>, bg: Option<&str>) -> FaceSpec {
    FaceSpec {
        fg: fg.map(|c| ColorRef::Palette(Arc::from(c))),
        bg: bg.map(|c| ColorRef::Palette(Arc::from(c))),
        ..FaceSpec::default()
    }
}

pub fn register_pill(reg: &mut Registrar<'_>, name: &str, fg: &str, bg: &str, bold: bool) -> FaceId {
    reg.face(
        name,
        FaceSpec {
            weight: bold.then_some(Weight(700)),
            pill: Some(true),
            ..palette_face(Some(fg), Some(bg))
        },
    )
}

/// The style of face `id` alone: its index in the style table is the face's id.
pub fn single(face: FaceId) -> StyleId {
    StyleId(face.0)
}

pub fn realizer(ed: &mut Editor) -> &mut Realizer {
    if faces(ed).theme.is_none() {
        bind_configured_theme(ed);
    }
    let gap = crate::option::opt(ed, PILL_GAP, BufferId::default(), ViewId::default());
    let minimum = crate::option::opt(
        ed,
        contrast::MINIMUM_CONTRAST,
        BufferId::default(),
        ViewId::default(),
    );
    let Editor { reg, ext, .. } = ed;
    let faces = ext.get_or_default::<Faces>();
    let realizer = match faces.realizer.take() {
        Some(realizer) => realizer,
        None => {
            faces.epoch += 1;
            let specs = effective_specs(&reg.faces, faces);
            let none = FxHashMap::default();
            let palette = faces.theme.as_ref().map_or(&none, |t| &t.palette);
            let highlights = contrast::HIGHLIGHTS.iter().filter_map(|name| reg.faces.id(name));
            let guard = contrast::Guard::new(minimum, highlights);
            Realizer::guarded(faces.epoch, &specs, palette, guard)
                .with_pill_gap(u8::try_from(gap).unwrap_or(u8::MAX))
        }
    };
    faces.realizer.insert(realizer)
}

/// Redisplay builds this before drawing any view, then borrows it alongside other editor state.
pub(crate) fn built_realizer(ext: &mut Extensions) -> Option<&mut Realizer> {
    ext.get_mut::<Faces>()?.realizer.as_mut()
}

pub fn table(ed: &mut Editor) -> Arc<StyleTable> {
    realizer(ed).table()
}

/// The style of face stack `stack` (bottom to top) drawn with `remap`.
pub fn realize(ed: &mut Editor, stack: &[FaceId], remap: &FaceRemap) -> StyleId {
    realizer(ed).realize(stack, remap)
}

pub fn face_style(ed: &mut Editor, id: FaceId) -> Option<(Style, bool)> {
    let realizer = realizer(ed);
    let style = *realizer.style(single(id))?;
    Some((style, realizer.extends(id)))
}

/// Bypass `ui.minimum_contrast` for overlays such as search hits on a PDF page.
pub fn theme_style(ed: &mut Editor, id: FaceId) -> Style {
    realizer(ed).unguarded(id)
}

/// Returns `None` on the grid and height in percent (100 for a missing face).
pub fn prose_look(ed: &mut Editor, id: FaceId) -> (Option<ned_text::ProseStyle>, u16) {
    let Some((style, _)) = face_style(ed, id) else {
        return (None, 100);
    };
    let prose = style
        .flags
        .contains(ned_display::StyleFlags::PROSE)
        .then(|| ned_text::ProseStyle::of(style.weight, style.italic));
    (prose, style.size_pct)
}

pub fn palette_color(ed: &Editor, key: &str) -> Option<Rgba> {
    ed.ext.get::<Faces>()?.theme.as_ref()?.palette.get(key).copied()
}

fn effective_specs(registered: &Defs<FaceId, FaceSpec>, faces: &Faces) -> Vec<FaceSpec> {
    registered
        .iter()
        .map(|(id, own)| {
            let themed = faces.theme.as_ref().and_then(|t| t.spec(id));
            let base = match themed {
                Some(themed) => FaceSpec {
                    extend: themed.extend.or(own.extend),
                    ..themed.clone()
                },
                None => own.clone(),
            };
            match faces.overrides.get(&id) {
                Some((over, _)) => base.under(over),
                None => base,
            }
        })
        .collect()
}

fn bind_configured_theme(ed: &mut Editor) {
    let name = crate::option::opt(ed, theme::UI_THEME, BufferId::default(), ViewId::default());
    let Err(err) = switch_theme(ed, &name) else {
        return;
    };
    ed.messages
        .push(format!("[ned][warning] {err}; using {DEFAULT_THEME}"));
    if let Err(err) = switch_theme(ed, DEFAULT_THEME) {
        ed.messages.push(format!("[ned][error] {err}"));
        faces(ed).theme = Some(Theme::default());
    }
}

pub fn switch_theme(ed: &mut Editor, name: &str) -> Result<(), ThemeError> {
    let mut def = find_theme(ed, name, 0)?;
    let mut warnings = std::mem::take(&mut def.warnings);
    let palette = def.colours(&mut warnings);
    for warning in warnings {
        ed.messages.push(format!("[ned][warning] {warning}"));
    }
    let bound = bind(ed, def, palette);
    faces(ed).theme = Some(bound);
    invalidate(ed);
    Ok(())
}

pub fn defined_theme(ed: &Editor, name: &str) -> Option<ThemeDef> {
    ed.ext
        .get::<Faces>()?
        .defined
        .get(name)
        .map(|(def, _)| ThemeDef::clone(def))
}

fn find_theme(ed: &Editor, name: &str, depth: usize) -> Result<ThemeDef, ThemeError> {
    let def = match defined_theme(ed, name) {
        Some(def) => def,
        None => parse_builtin(name)?,
    };
    with_parents(ed, def, depth)
}

fn find_builtin(ed: &Editor, name: &str, depth: usize) -> Result<ThemeDef, ThemeError> {
    with_parents(ed, parse_builtin(name)?, depth)
}

/// A theme inheriting its own name starts from the built-in theme it shadows.
fn with_parents(ed: &Editor, def: ThemeDef, depth: usize) -> Result<ThemeDef, ThemeError> {
    let Some(parent) = &def.inherits else {
        return Ok(def);
    };
    if depth >= MAX_THEME_DEPTH {
        return Err(ThemeError(Arc::from(format!(
            "theme `{}` inherits more than {MAX_THEME_DEPTH} deep",
            def.name
        ))));
    }
    let parent = if parent == &def.name {
        find_builtin(ed, parent, depth + 1)?
    } else {
        find_theme(ed, parent, depth + 1)?
    };
    Ok(parent.overlaid(def))
}

pub fn builtin_source(name: &str) -> Option<&'static str> {
    theme::builtin(name)
}

pub fn builtin_names() -> impl Iterator<Item = &'static str> {
    theme::builtin_names()
}

pub fn builtin_file(name: &str) -> String {
    format!("runtime/themes/{name}.toml")
}

fn parse_builtin(name: &str) -> Result<ThemeDef, ThemeError> {
    let source =
        builtin_source(name).ok_or_else(|| ThemeError(Arc::from(format!("unknown theme `{name}`"))))?;
    theme::parse(source, &builtin_file(name))
}

fn bind(ed: &mut Editor, def: ThemeDef, palette: FxHashMap<Arc<str>, Rgba>) -> Theme {
    let mut bound: Vec<(FaceId, FaceSpec)> = Vec::with_capacity(def.faces.len());
    for (name, desc) in def.faces {
        let id = ensure_face(ed, &name);
        bound.push((id, desc.bind(|inherited| ensure_face(ed, inherited))));
    }
    bound.sort_by_key(|(id, _)| *id);
    Theme {
        name: def.name,
        kind: def.kind,
        palette,
        faces: bound,
    }
}

pub fn current_theme(ed: &Editor) -> Option<Arc<str>> {
    Some(Arc::clone(&ed.ext.get::<Faces>()?.theme.as_ref()?.name))
}

pub fn theme_kind(ed: &Editor) -> ThemeKind {
    ed.ext
        .get::<Faces>()
        .and_then(|f| f.theme.as_ref())
        .map_or(ThemeKind::Dark, |t| t.kind)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeOrigin {
    Builtin,
    Defined,
}

pub fn theme_origin(ed: &Editor, name: &str) -> Option<(ThemeOrigin, ThemeKind)> {
    if let Some((def, _)) = ed.ext.get::<Faces>().and_then(|f| f.defined.get(name)) {
        // A child of a light theme stays light when it omits `kind`.
        let kind = if def.kind_given {
            def.kind
        } else {
            find_theme(ed, name, 0).map_or(def.kind, |merged| merged.kind)
        };
        return Some((ThemeOrigin::Defined, kind));
    }
    let light = header_entry(builtin_source(name)?, "kind") == Some("light");
    let kind = if light { ThemeKind::Light } else { ThemeKind::Dark };
    Some((ThemeOrigin::Builtin, kind))
}

pub fn theme_unit(ed: &Editor, name: &str) -> Option<UnitId> {
    ed.ext.get::<Faces>()?.defined.get(name).map(|(_, unit)| *unit)
}

/// Assumes built-in themes put each header entry on its own line.
fn header_entry<'a>(source: &'a str, key: &str) -> Option<&'a str> {
    source
        .lines()
        .skip_while(|line| line.trim() != "[theme]")
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
        .filter_map(|line| line.split_once('='))
        .find(|(entry, _)| entry.trim() == key)
        .map(|(_, value)| value.trim().trim_matches('"'))
}

pub fn theme_names(ed: &Editor) -> Vec<Arc<str>> {
    let mut names: Vec<Arc<str>> = builtin_names().map(Arc::from).collect();
    if let Some(faces) = ed.ext.get::<Faces>() {
        names.extend(faces.defined.keys().cloned());
    }
    names.sort();
    names.dedup();
    names
}

/// Rollback restores a previous definition only if its unit is still live.
pub fn define_theme(reg: &mut Registrar<'_>, def: ThemeDef) {
    let unit = reg.unit();
    let name = Arc::clone(&def.name);
    let ed = reg.editor();
    let previous = faces(ed).defined.insert(Arc::clone(&name), (Arc::new(def), unit));
    if builtin_source(&name).is_some() && faces(ed).shadowed.insert(Arc::clone(&name)) {
        ed.messages.push(format!(
            "[ned] the theme `{name}` you defined shadows the built-in one of that name"
        ));
    }
    rebind_if_bound(ed, &name);
    reg.record(move |cx| {
        let ed = cx.editor();
        let held = faces(ed)
            .defined
            .get(&name)
            .is_some_and(|(_, owner)| *owner == unit);
        if !held {
            return;
        }
        match previous.filter(|(_, owner)| *owner == unit || ed.units.get(*owner).is_some()) {
            Some(previous) => faces(ed).defined.insert(Arc::clone(&name), previous),
            None => faces(ed).defined.remove(&name),
        };
        rebind_if_bound(ed, &name);
    });
}

fn rebind_if_bound(ed: &mut Editor, name: &str) {
    let Some(bound) = current_theme(ed) else {
        return;
    };
    if &*bound != name && !inherits_from(ed, &bound, name) {
        return;
    }
    if let Err(err) = switch_theme(ed, &bound) {
        ed.messages.push(format!("[ned][warning] {err}"));
    }
}

/// Following a shadowed built-in does not imply a dependency on the user's definition.
fn inherits_from(ed: &Editor, theme: &str, ancestor: &str) -> bool {
    let mut at: Arc<str> = Arc::from(theme);
    let mut builtin = false;
    for _ in 0..MAX_THEME_DEPTH {
        let defined = ed
            .ext
            .get::<Faces>()
            .and_then(|f| f.defined.get(&at))
            .filter(|_| !builtin);
        let parent = match defined {
            Some((def, _)) => def.inherits.clone(),
            None => builtin_source(&at)
                .and_then(|source| header_entry(source, "inherits"))
                .map(Arc::from),
        };
        let Some(parent) = parent else {
            return false;
        };
        builtin = parent == at;
        if !builtin && &*parent == ancestor {
            return true;
        }
        at = parent;
    }
    false
}

pub fn set_override(reg: &mut Registrar<'_>, name: &str, spec: FaceSpec) -> FaceId {
    let unit = reg.unit();
    let ed = reg.editor();
    let id = ensure_face(ed, name);
    let previous = faces(ed).overrides.insert(id, (spec, unit));
    invalidate(ed);
    reg.record(move |cx| {
        let ed = cx.editor();
        let held = faces(ed)
            .overrides
            .get(&id)
            .is_some_and(|(_, owner)| *owner == unit);
        if !held {
            return;
        }
        match previous.filter(|(_, owner)| *owner == unit || ed.units.get(*owner).is_some()) {
            Some(previous) => faces(ed).overrides.insert(id, previous),
            None => faces(ed).overrides.remove(&id),
        };
        invalidate(ed);
    });
    id
}

pub fn reset_override(ed: &mut Editor, id: FaceId) -> bool {
    let removed = faces(ed).overrides.remove(&id).is_some();
    if removed {
        invalidate(ed);
    }
    removed
}

/// The built-in theme omits `extend` for these faces. Supply it until their features register them.
const EXTENDING: [&str; 8] = [
    "region",
    "secondary-selection",
    "hl-line",
    "completion-current",
    "completion-popup-current",
    "goto-preview-line",
    "git-section-heading",
    "git-section-highlight",
];

pub const VARIABLE_PITCH_FACE: &str = "variable-pitch";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    contrast::install_options(reg)?;
    scale::install(reg)?;
    let bold = FaceSpec {
        weight: Some(Weight(700)),
        ..FaceSpec::default()
    };
    let italic = FaceSpec {
        slant: Some(Slant::Italic),
        ..FaceSpec::default()
    };
    let variable = FaceSpec {
        pitch: Some(Pitch::Variable),
        ..FaceSpec::default()
    };
    for (name, spec) in [
        ("bold", bold),
        ("italic", italic),
        (VARIABLE_PITCH_FACE, variable),
    ] {
        if reg.editor().reg.faces.id(name).is_none() {
            reg.face(name, spec);
        }
    }
    let ed = reg.editor();
    for name in EXTENDING {
        let id = ensure_face(ed, name);
        if let Some(spec) = ed.reg.faces.get_mut(id) {
            spec.extend.get_or_insert(true);
        }
    }
    Ok(())
}
