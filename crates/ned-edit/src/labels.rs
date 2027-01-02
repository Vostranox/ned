// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Jump labels for visible lines and matches. Assign shorter labels to earlier targets,
//! starting in the invoking window.

use std::ops::Range;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, FaceId, Pos, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::face::spec::parse_color;
use ned_core::face::{self, ColorRef, FaceSpec, Underline, Weight, palette_face};
use ned_core::keymap::describe::KeyNames;
use ned_core::option::{OptType, opt};
use ned_core::prompt::buffer::in_secret;
use ned_core::prompt::keys::{ascii_of, char_of};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops;
use ned_display::UnderlineKind;
use ned_layout::{LineNumbers, NumberMode};
use ned_search::buffer::Searcher;
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, RegionState, Selection, StyledText, Text};

use crate::goto;

ned_core::option_enum! {
    pub enum LabelStyle {
        Block = "block",
        Text = "text",
        Pill = "pill",
    }
}

ned_core::declare_options! {
    /// How `jump.line` and isearch's `\<search>\[isearch.jump_label]` draw a label's keys, in the gutter and over a match alike: `text`,
    /// each key a bold character in the accent colour, no box; `block`, each key on a tight rounded block of
    /// the accent colour; `pill`, the keys on one chip.
    pub LABEL_STYLE: LabelStyle = "jump.label_style", default LabelStyle::Text, scopes GLOBAL,
        example LabelStyle::Pill;
    /// The labels' accent colour, in every style, in the gutter and over a match: a bare key's
    /// colour, a block's or a pill's, the keys dark on it. A palette name or `#rrggbb`; nil keeps the
    /// theme's (`jump-label`, `jump-label-text`: yellow), which a colour here wins over.
    pub LABEL_COLOR: Option<Arc<str>> = "jump.label_color", default None, scopes GLOBAL,
        type OptType::Optional(Box::new(OptType::Color)), example Some(Arc::from("#ff79c6"));
    /// Whether the labels dim the second key of a two-key label (`jump-label-second`); by default
    /// every key is drawn alike, quicker to read at a glance.
    pub LABEL_SECOND_DIM: bool = "jump.label_second_dim", default false, scopes GLOBAL, example true;
}

/// Home-row keys come first. Reserve initial digits for line numbers.
pub const KEYS: &str = "nrtsgyhaeildcfou";

pub const LABEL_FACE: &str = "jump-label";

pub const BLOCK_FACE: &str = "jump-label-block";

pub const PILL_FACE: &str = "jump-label-pill";

pub const TEXT_FACE: &str = "jump-label-text";

/// The colour option owns this face's spec.
pub const COLOR_FACE: &str = "jump-label-color";

pub const SECOND_FACE: &str = "jump-label-second";

pub const MATCH_FACE: &str = "jump-match";

pub const BACKDROP_FACE: &str = "jump-backdrop";

const NAMESPACE: &str = "avy";

/// Labels take priority over the marked matches and the backdrop.
const PRIORITY: i32 = 1000;

const MATCH_PRIORITY: i32 = 990;

/// The backdrop covers lower-priority highlights so the text behind the matches and labels dims.
const BACKDROP_PRIORITY: i32 = 980;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Spot {
    pub view: ViewId,
    pub pos: Pos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
    spot: Spot,
    place: Place,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Gutter,
    /// Over the first cells of a match. The highlight runs from the spot to this exclusive end.
    Match(Pos),
}

/// Smaller subtrees first give earlier targets shorter labels (`n ≥ b ≥ 2`).
/// Use integers because a floating-point logarithm can round up at `b^d − 1`.
/// Derived from avy's `avy-tree` and `avy-subdiv` (GPL-3.0-or-later,
/// `docs/legal/THIRD_PARTY.d/editor-ports.md`).
fn subdiv(n: usize, b: usize) -> Vec<usize> {
    let (mut x1, mut x2) = (1, b);
    while let Some(next) = x2.checked_mul(b).filter(|&next| next <= n) {
        x1 = x2;
        x2 = next;
    }
    let n2 = n.saturating_sub(x2) / (x2 - x1);
    let n1 = b.saturating_sub(n2 + 1);
    let mut sizes = vec![x1; n1];
    sizes.push(n.saturating_sub(n1 * x1 + n2 * x2));
    sizes.extend(std::iter::repeat_n(x2, n2));
    sizes
}

/// With only one key, any longer label would start with the first target's complete label.
pub fn labels(n: usize, keys: &[char]) -> Vec<String> {
    let mut out = Vec::with_capacity(n);
    match keys {
        [] => {}
        [only] => out.extend((n > 0).then(|| only.to_string())),
        _ => label_tree(n, keys, &mut String::new(), &mut out),
    }
    out
}

fn label_tree(n: usize, keys: &[char], prefix: &mut String, out: &mut Vec<String>) {
    if n < keys.len() {
        out.extend(keys[..n].iter().map(|k| format!("{prefix}{k}")));
        return;
    }
    for (&key, size) in keys.iter().zip(subdiv(n, keys.len())) {
        prefix.push(key);
        match size {
            0 => {}
            1 => out.push(prefix.clone()),
            _ => label_tree(size, keys, prefix, out),
        }
        prefix.pop();
    }
}

fn windows(ed: &Editor, view: ViewId) -> Vec<ViewId> {
    let tab = ned_core::view::ops::locate(ed, view).and_then(|at| ed.frames.get(at.frame)?.tabs.get(at.tab));
    let mut all = tab.map(|t| t.windows()).unwrap_or_default();
    if let Some(at) = all.iter().position(|&v| v == view) {
        all.rotate_left(at);
    } else {
        all.insert(0, view);
    }
    all
}

/// Clamp the last snapshot's visible ranges to character boundaries in the current text.
fn shown(ed: &Editor, view: ViewId) -> Option<(Text, Vec<Range<Pos>>)> {
    let v = ed.views.get(view)?;
    let text = ed.buffers.get(v.buffer)?.text().clone();
    let clamp = |p: Pos| text.floor_char_boundary(p.min(text.len()));
    let parts = v.shown.iter().map(|r| clamp(r.start)..clamp(r.end)).collect();
    Some((text, parts))
}

fn line_starts(ed: &Editor, view: ViewId) -> Vec<Target> {
    let mut targets = Vec::new();
    for w in windows(ed, view) {
        let Some((text, parts)) = shown(ed, w) else {
            continue;
        };
        let mut next = 0;
        for part in parts {
            let first = text.line_of(part.start).max(next);
            let last = text.line_of(part.end.saturating_sub(1).max(part.start));
            for line in first..=last {
                let pos = text.line_range(line).start;
                if pos < text.len() {
                    targets.push(Target {
                        spot: Spot { view: w, pos },
                        place: Place::Gutter,
                    });
                }
            }
            next = last.saturating_add(1);
        }
    }
    targets
}

fn match_starts(ed: &Editor, view: ViewId, searcher: &Searcher, bound: Option<&Range<Pos>>) -> Vec<Target> {
    let mut targets = Vec::new();
    let buffer = ed.views.get(view).map(|v| v.buffer);
    for w in windows(ed, view) {
        let Some((text, parts)) = shown(ed, w) else {
            continue;
        };
        // As for the search's own highlights, the bound limits even a greedy match.
        // Assertions can still see following text.
        let parts: Vec<Range<Pos>> = match bound {
            None => parts,
            Some(_) if ed.views.get(w).map(|v| v.buffer) != buffer => continue,
            Some(b) => parts
                .into_iter()
                .map(|p| p.start.max(b.start)..p.end.min(b.end))
                .filter(|p| p.start < p.end)
                .collect(),
        };
        // Only what is on screen (a minified line holds megabytes).
        for part in parts {
            // If the engine gives up, targets already found stay in the list.
            let _ = searcher.for_each_within(&text, part, |m| {
                if !m.is_empty() {
                    targets.push(Target {
                        spot: Spot {
                            view: w,
                            pos: m.start,
                        },
                        place: Place::Match(m.end),
                    });
                }
            });
        }
    }
    targets
}

enum Choice {
    Spot(Spot),
    Line(u32),
    Nothing,
}

enum Read {
    Label(usize),
    Digit(char),
    Escape,
}

type WindowStamp = (ViewId, BufferId, ned_base::Version);

async fn choose(
    core: &AsyncCx,
    inv: &Invocation,
    targets: &[Target],
    original: &[WindowStamp],
    digits: bool,
) -> Result<Choice, CmdError> {
    match targets {
        [] => return Ok(Choice::Nothing),
        [only] if !digits => return Ok(Choice::Spot(only.spot)),
        _ => {}
    }
    let keys: Vec<char> = KEYS.chars().collect();
    let labels = labels(targets.len(), &keys);
    let second_dim = core.update(|cx| {
        let ed = cx.editor();
        let (style, color) = (
            opt(ed, LABEL_STYLE, inv.buffer, inv.view),
            opt(ed, LABEL_COLOR, inv.buffer, inv.view),
        );
        color_keys(ed, style, color.as_deref().and_then(parse_color));
        opt(ed, LABEL_SECOND_DIM, inv.buffer, inv.view)
    })?;
    let width = labels.iter().map(String::len).max().unwrap_or(0);
    let gutters = core.update(|cx| open_gutters(cx.editor(), targets, width))?;
    let read = read_label(core, inv, second_dim, targets, &labels, original, digits).await;
    core.update(|cx| close_gutters(cx.editor(), gutters))?;
    match read? {
        Read::Label(i) => {
            let spot = targets[i].spot;
            // Other windows may have received output while the prompt was open.
            let chosen = core.update(|cx| window_stamp(cx.editor(), spot.view))??;
            if !original.contains(&chosen) {
                return Err(CmdError::Cancelled);
            }
            Ok(Choice::Spot(spot))
        }
        Read::Digit(d) => line_number(core, inv, d).await,
        Read::Escape => Ok(Choice::Nothing),
    }
}

fn window_stamp(ed: &mut Editor, view: ViewId) -> Result<WindowStamp, CmdError> {
    let buffer = ned_core::view::flushed_buffer_of(ed, view).map_err(|_| CmdError::Cancelled)?;
    let version = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?.version();
    Ok((view, buffer, version))
}

fn snapshot(ed: &mut Editor, inv: &Invocation) -> Result<Vec<WindowStamp>, CmdError> {
    crate::stale::check_view(ed, inv)?;
    windows(ed, inv.view)
        .into_iter()
        .map(|view| window_stamp(ed, view))
        .collect()
}

async fn read_label(
    core: &AsyncCx,
    inv: &Invocation,
    second_dim: bool,
    targets: &[Target],
    labels: &[String],
    original: &[WindowStamp],
    digits: bool,
) -> Result<Read, CmdError> {
    let secret = core.read(|r| in_secret(r.editor(), inv))?;
    let mut typed = String::new();
    let mut label = String::new();
    loop {
        core.update(|cx| draw(cx.editor(), second_dim, targets, labels, &typed, original))?;
        let key = prompt::read_key(core, Asker::of(inv), &label).await;
        core.update(|cx| clear(cx.editor(), original))?;
        let key = key?;
        match char_of(ascii_of(key)) {
            Some('\x1b') => return Ok(Read::Escape),
            Some(d) if digits && typed.is_empty() && d.is_ascii_digit() => return Ok(Read::Digit(d)),
            Some(c) if continues(labels, &typed, c) => {
                typed.push(c);
                label.clear();
                if let Some(i) = labels.iter().position(|l| *l == typed) {
                    return Ok(Read::Label(i));
                }
            }
            c => {
                // `Messages` keeps the refusal, and no key of a secret belongs there.
                let shown = if secret {
                    String::new()
                } else {
                    format!(": {}", c.map_or_else(|| key.to_string(), String::from))
                };
                core.update(|cx| {
                    let ed = cx.editor();
                    let quit = KeyNames::here(ed).key_in("question", "prompt.abort");
                    label = format!("No such candidate{shown}, hit `{quit}' to quit.");
                    ed.messages.push(Arc::from(label.as_str()));
                })?;
            }
        }
    }
}

fn open_gutters(ed: &mut Editor, targets: &[Target], width: usize) -> Vec<(ViewId, Option<LineNumbers>)> {
    let blank = LineNumbers {
        mode: NumberMode::Blank,
        min_digits: u32::try_from(width).unwrap_or(u32::MAX),
        ..LineNumbers::RELATIVE
    };
    let mut views: Vec<ViewId> = targets
        .iter()
        .filter(|t| t.place == Place::Gutter)
        .map(|t| t.spot.view)
        .collect();
    views.dedup();
    views.retain(|&v| {
        ed.views
            .get(v)
            .is_some_and(|v| v.layout.numbers().mode == NumberMode::Off)
    });
    views
        .into_iter()
        .map(|v| (v, goto::show_numbers(ed, v, Some(blank))))
        .collect()
}

fn close_gutters(ed: &mut Editor, gutters: Vec<(ViewId, Option<LineNumbers>)>) {
    for (view, numbers) in gutters {
        goto::show_numbers(ed, view, numbers);
    }
}

fn continues(labels: &[String], typed: &str, c: char) -> bool {
    labels
        .iter()
        .any(|l| l.strip_prefix(typed).is_some_and(|rest| rest.starts_with(c)))
}

async fn line_number(core: &AsyncCx, inv: &Invocation, digit: char) -> Result<Choice, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from("Goto line: "),
        history: Some(Arc::from("goto-line")),
        initial: Initial::Text(Arc::from(digit.to_string())),
    };
    match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(typed) => {
            Ok(goto::parse(&typed).map_or(Choice::Nothing, |(line, _)| Choice::Line(line)))
        }
        _ => Ok(Choice::Nothing),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Faces {
    key: FaceId,
    second: Option<FaceId>,
    backdrop: FaceId,
    matched: FaceId,
}

impl Faces {
    fn of(ed: &Editor, second_dim: bool) -> Option<Faces> {
        let id = |name| ed.reg.faces.id(name);
        Some(Faces {
            key: id(COLOR_FACE)?,
            second: id(SECOND_FACE).filter(|_| second_dim),
            backdrop: id(BACKDROP_FACE)?,
            matched: id(MATCH_FACE)?,
        })
    }
}

fn key_face(style: LabelStyle) -> &'static str {
    match style {
        LabelStyle::Block => BLOCK_FACE,
        LabelStyle::Text => TEXT_FACE,
        LabelStyle::Pill => PILL_FACE,
    }
}

fn key_spec(style: LabelStyle, label: FaceId) -> FaceSpec {
    let on_label = FaceSpec {
        inherit: [label].into_iter().collect(),
        ..FaceSpec::default()
    };
    match style {
        LabelStyle::Block => FaceSpec {
            block: Some(true),
            ..on_label
        },
        LabelStyle::Pill => FaceSpec {
            pill: Some(true),
            ..on_label
        },
        LabelStyle::Text => FaceSpec {
            fg: Some(ColorRef::Palette(Arc::from("yellow"))),
            weight: Some(Weight(700)),
            ..FaceSpec::default()
        },
    }
}

fn color_spec(style: LabelStyle, face: FaceId, color: Option<ColorRef>) -> FaceSpec {
    let (fg, bg) = match style {
        LabelStyle::Text => (color, None),
        LabelStyle::Block | LabelStyle::Pill => (None, color),
    };
    FaceSpec {
        fg,
        bg,
        inherit: [face].into_iter().collect(),
        ..FaceSpec::default()
    }
}

fn color_keys(ed: &mut Editor, style: LabelStyle, color: Option<ColorRef>) {
    let Some(style_face) = ed.reg.faces.id(key_face(style)) else {
        return;
    };
    let spec = color_spec(style, style_face, color);
    let id = face::ensure_face(ed, COLOR_FACE);
    if let Some(own) = ed.reg.faces.get_mut(id).filter(|own| **own != spec) {
        *own = spec;
        face::invalidate(ed);
    }
}

fn label_text(rest: &str, faces: &Faces) -> StyledText {
    let at = |i: usize| u32::try_from(i).unwrap_or(u32::MAX);
    let (next, end) = (at(rest.chars().next().map_or(0, char::len_utf8)), at(rest.len()));
    // The first face listed is drawn on top.
    let dimmed = faces.second.map(|second| (next..end, second));
    let spans = dimmed.into_iter().chain([(0..end, faces.key)]);
    StyledText {
        text: Arc::from(rest),
        faces: spans.filter(|(r, _)| !r.is_empty()).collect(),
    }
}

fn decoration(view: ViewId, range: Range<Pos>, kind: DecorKind, priority: i32) -> Decoration {
    Decoration {
        range,
        kind,
        priority,
        scope: DecorScope::View(view),
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

/// Keep an empty gutter label on excluded lines so their numbers stay hidden.
fn target_decorations(target: &Target, rest: Option<&str>, faces: &Faces) -> Vec<Decoration> {
    let Spot { view, pos } = target.spot;
    let text = |rest| label_text(rest, faces);
    match target.place {
        Place::Gutter => {
            let text = rest.map_or_else(StyledText::default, text);
            vec![decoration(view, pos..pos, DecorKind::Gutter { text }, PRIORITY)]
        }
        Place::Match(end) => {
            let over = rest
                .map(|rest| decoration(view, pos..pos, DecorKind::Overlay { text: text(rest) }, PRIORITY));
            let face = faces.matched;
            let matched = decoration(view, pos..end, DecorKind::Highlight { face }, MATCH_PRIORITY);
            std::iter::once(matched).chain(over).collect()
        }
    }
}

fn backdrop(view: ViewId, shown: Range<Pos>, faces: &Faces) -> Decoration {
    let face = faces.backdrop;
    decoration(view, shown, DecorKind::Highlight { face }, BACKDROP_PRIORITY)
}

fn draw(
    ed: &mut Editor,
    second_dim: bool,
    targets: &[Target],
    labels: &[String],
    typed: &str,
    original: &[WindowStamp],
) {
    let (Some(ns), Some(faces)) = (ed.reg.namespaces.id(NAMESPACE), Faces::of(ed, second_dim)) else {
        return;
    };
    let mut views: Vec<ViewId> = targets.iter().map(|t| t.spot.view).collect();
    views.dedup();
    let mut decorations: Vec<Decoration> = views
        .into_iter()
        .filter_map(|view| {
            let (_, parts) = shown(ed, view)?;
            let shown = parts.first()?.start..parts.last()?.end;
            Some(backdrop(view, shown, &faces))
        })
        .collect();
    for (target, label) in targets.iter().zip(labels) {
        let rest = label.strip_prefix(typed);
        decorations.extend(target_decorations(target, rest, &faces));
    }
    let mut by_buffer: Vec<(BufferId, Vec<Decoration>)> = Vec::new();
    for decoration in decorations {
        let DecorScope::View(view) = decoration.scope else {
            continue;
        };
        // Redrawing a prefix must never put the old labels on a replacement buffer.
        let Some(&(_, buffer, _)) = original.iter().find(|&&(v, _, _)| v == view) else {
            continue;
        };
        match by_buffer.iter_mut().find(|(b, _)| *b == buffer) {
            Some((_, decorations)) => decorations.push(decoration),
            None => by_buffer.push((buffer, vec![decoration])),
        }
    }
    for (buffer, decorations) in by_buffer {
        ed.flush(buffer);
        if let Some(b) = ed.buffers.get_mut(buffer) {
            b.derived().decor.replace(ns, None, decorations);
        }
    }
}

fn clear(ed: &mut Editor, original: &[WindowStamp]) {
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    let mut buffers: Vec<_> = original.iter().map(|&(_, b, _)| b).collect();
    buffers.sort();
    buffers.dedup();
    for buffer in buffers {
        ed.flush(buffer);
        if let Some(b) = ed.buffers.get_mut(buffer) {
            b.derived().decor.replace(ns, None, Vec::new());
        }
    }
}

fn jump(cx: &mut Cx<'_>, from: ViewId, spot: Spot) -> CmdResult {
    let ed = cx.editor();
    ned_core::view::flushed_buffer_of(ed, from)?;
    if let Some(v) = ed.views.get(from) {
        let (buffer, head, mark) = (v.buffer, v.sels.primary().head, v.sels.primary().mark);
        ops::push_mark(ed, buffer, mark, head);
    }
    if spot.view != from {
        ned_core::view::ops::select(ed, spot.view).map_err(|e| CmdError::user(e.to_string()))?;
    }
    let ed = cx.editor();
    let buffer = ed
        .views
        .get(spot.view)
        .map(|v| v.buffer)
        .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
    let pos = ed
        .buffers
        .get(buffer)
        .map_or(0, |b| b.text().floor_char_boundary(spot.pos.min(b.text().len())));
    if let Some(v) = ed.views.get_mut(spot.view) {
        let i = v.sels.primary_index();
        v.sels.set(i, Selection::at(pos));
        v.sels.set_region(RegionState::Inactive);
    }
    Ok(())
}

fn to_indentation(ed: &mut Editor, view: ViewId) {
    let Some(v) = ed.views.get(view) else {
        return;
    };
    let (buffer, head) = (v.buffer, v.sels.primary().head);
    let Some(text) = ed.buffers.get(buffer).map(|b| b.text()) else {
        return;
    };
    let line = text.line_range(text.line_of(head));
    let indent = text
        .get_slice(line.clone())
        .map(|s| {
            s.to_cow()
                .bytes()
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .count()
        })
        .unwrap_or(0);
    if let Some(v) = ed.views.get_mut(view) {
        let i = v.sels.primary_index();
        v.sels.set(i, Selection::at(line.start + indent));
    }
}

fn jump_line(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (original, targets) = core.update(|cx| {
            snapshot(cx.editor(), &inv).map(|original| (original, line_starts(cx.editor(), inv.view)))
        })??;
        match choose(&core, &inv, &targets, &original, true).await? {
            Choice::Spot(spot) => core.update(|cx| {
                jump(cx, inv.view, spot)?;
                to_indentation(cx.editor(), spot.view);
                Ok(())
            })?,
            Choice::Line(line) => core.update(|cx| {
                let ed = cx.editor();
                crate::stale::check_view(ed, &inv)?;
                ed.flush(inv.buffer);
                let text = ed
                    .views
                    .get(inv.view)
                    .and_then(|v| ed.buffers.get(v.buffer))
                    .map(|b| b.text())
                    .ok_or_else(|| CmdError::user(ned_core::view::WINDOW_CLOSED))?;
                let spot = Spot {
                    view: inv.view,
                    pos: goto::position(text, line, 0),
                };
                jump(cx, inv.view, spot)?;
                to_indentation(cx.editor(), inv.view);
                Ok(())
            })?,
            Choice::Nothing => Ok(()),
        }
    })
}

pub(crate) async fn jump_to_matches(
    core: &AsyncCx,
    inv: &Invocation,
    searcher: &Searcher,
    bound: Option<Range<Pos>>,
) -> CmdResult {
    let (original, targets) = core.update(|cx| {
        snapshot(cx.editor(), inv).map(|original| {
            (
                original,
                match_starts(cx.editor(), inv.view, searcher, bound.as_ref()),
            )
        })
    })??;
    match choose(core, inv, &targets, &original, false).await? {
        Choice::Spot(spot) => core.update(|cx| jump(cx, inv.view, spot))?,
        Choice::Line(_) | Choice::Nothing => Ok(()),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let palette = |name: &str| Some(ColorRef::Palette(Arc::from(name)));
    let label = reg.face(
        LABEL_FACE,
        FaceSpec {
            fg: palette("bg"),
            bg: palette("yellow"),
            weight: Some(Weight(700)),
            ..FaceSpec::default()
        },
    );
    for style in [LabelStyle::Block, LabelStyle::Text, LabelStyle::Pill] {
        reg.face(key_face(style), key_spec(style, label));
    }
    reg.face(
        SECOND_FACE,
        FaceSpec {
            fg: palette("orange"),
            weight: Some(Weight(400)),
            ..FaceSpec::default()
        },
    );
    reg.face(BACKDROP_FACE, palette_face(Some("fg-dim"), None));
    reg.face(
        MATCH_FACE,
        FaceSpec {
            fg: palette("fg"),
            underline: Some(Underline {
                kind: UnderlineKind::Line,
                color: palette("fg-dim"),
            }),
            ..FaceSpec::default()
        },
    );
    install_options(reg)?;
    color_keys(reg.editor(), (LABEL_STYLE.default)(), None);
    let namespaces = &mut reg.editor().reg.namespaces;
    if namespaces.id(NAMESPACE).is_none() {
        let rank = i32::try_from(namespaces.len()).unwrap_or(i32::MAX);
        namespaces.insert(Arc::from(NAMESPACE), rank).ok_or_else(|| {
            RegisterError::Invalid(Arc::from("no decoration namespace is left for the jump labels"))
        })?;
    }
    reg.command(CommandDef::anywhere(
        "jump.line",
        "Jump to a visible line chosen by its label (or a line number after a digit), then to its \
         indentation.",
        Handler::Async(jump_line),
    ))?;
    Ok(())
}
