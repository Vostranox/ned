// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Realize face stacks from bottom to top, blending translucent colours in sRGB.
//! The style table is append-only within an epoch. A single face's style index must
//! match its face id so redisplay can use it directly.

use std::cell::RefCell;
use std::sync::Arc;

use ned_base::FaceId;
use ned_display::{IconShape, Rgba, Style, StyleFlags, StyleId, StyleTable, UnderlineKind};
use ned_text::LiteralColors;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::contrast::Guard;
use super::spec::{ColorRef, FOREGROUND, FaceSpec, Height, Off, Pitch, Slant};
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FaceRemap {
    /// Pairs in lookup order. The first match wins.
    pub remaps: SmallVec<[(FaceId, FaceId); 2]>,
}

impl FaceRemap {
    pub fn map(&self, f: FaceId) -> FaceId {
        self.remaps
            .iter()
            .find(|(from, _)| *from == f)
            .map_or(f, |(_, to)| *to)
    }

    /// Draws `from` as `to` from now on (`to == from` removes the remap).
    pub fn set(&mut self, from: FaceId, to: FaceId) {
        self.remaps.retain(|(f, _)| *f != from);
        if to != from {
            self.remaps.push((from, to));
        }
    }
}

/// 10.5 pt, in tenths of a point.
const DEFAULT_HEIGHT: u32 = 105;

/// Threshold for `distant_fg` in [`color_distance`] units.
const NEAR_SAME_COLOR: u64 = 30_000;

/// `Fg` follows the final text colour, including any contrast adjustment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paint {
    Fg,
    Color(Rgba),
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Attrs {
    fg: Option<Rgba>,
    bg: Option<Rgba>,
    underline: Option<(UnderlineKind, Paint)>,
    weight: Option<u16>,
    italic: Option<bool>,
    height: Option<Height>,
    boxed: Option<(Paint, u8)>,
    overline: Option<Paint>,
    strike: Option<Paint>,
    distant_fg: Option<Rgba>,
    extend: Option<bool>,
    hatch: Option<bool>,
    graph: Option<bool>,
    icon: Option<IconShape>,
    pill: Option<bool>,
    block: Option<bool>,
    pitch: Option<Pitch>,
    highlight: Option<bool>,
    off: Off,
}

impl Attrs {
    /// An unknown palette key leaves the colour unspecified, so underlines and boxes use the foreground.
    fn own(spec: &FaceSpec, palette: &FxHashMap<Arc<str>, Rgba>) -> Attrs {
        let color = |c: &Option<ColorRef>| match c {
            Some(ColorRef::Rgba(rgba)) => Some(*rgba),
            Some(ColorRef::Palette(key)) => palette.get(key).copied(),
            None => None,
        };
        let paint = |c: &Option<ColorRef>| match c {
            Some(ColorRef::Palette(key)) if &**key == FOREGROUND => Some(Paint::Fg),
            other => color(other).map(Paint::Color),
        };
        Attrs {
            fg: color(&spec.fg),
            bg: color(&spec.bg),
            underline: spec
                .underline
                .as_ref()
                .map(|u| (u.kind, paint(&u.color).unwrap_or(Paint::Fg))),
            weight: spec.weight.map(|w| w.0),
            italic: spec.slant.map(|s| s == Slant::Italic),
            height: spec.height,
            boxed: spec
                .boxed
                .as_ref()
                .map(|b| (paint(&b.color).unwrap_or(Paint::Fg), b.width)),
            overline: paint(&spec.overline),
            strike: paint(&spec.strike),
            distant_fg: color(&spec.distant_fg),
            extend: spec.extend,
            hatch: spec.hatch,
            graph: spec.graph,
            icon: spec.icon,
            pill: spec.pill,
            block: spec.block,
            pitch: spec.pitch,
            highlight: None,
            off: spec.off,
        }
    }

    /// Relative height scales the parent's height when present.
    fn inherit(&mut self, parent: &Attrs) {
        fn fill<T: Clone>(own: &mut Option<T>, parent: &Option<T>) {
            if own.is_none() {
                own.clone_from(parent);
            }
        }
        fill(&mut self.fg, &parent.fg);
        fill(&mut self.bg, &parent.bg);
        // Explicitly disabling a decoration also blocks inheritance.
        fn fill_decoration<T: Clone>(
            own: &mut Option<T>,
            parent: &Option<T>,
            off: &mut Off,
            parent_off: Off,
            which: Off,
        ) {
            if own.is_none() && !off.contains(which) {
                own.clone_from(parent);
                *off |= parent_off & which;
            }
        }
        let parent_off = parent.off;
        fill_decoration(
            &mut self.underline,
            &parent.underline,
            &mut self.off,
            parent_off,
            Off::UNDERLINE,
        );
        fill(&mut self.weight, &parent.weight);
        fill(&mut self.italic, &parent.italic);
        fill_decoration(
            &mut self.boxed,
            &parent.boxed,
            &mut self.off,
            parent_off,
            Off::BOX,
        );
        fill_decoration(
            &mut self.overline,
            &parent.overline,
            &mut self.off,
            parent_off,
            Off::OVERLINE,
        );
        fill_decoration(
            &mut self.strike,
            &parent.strike,
            &mut self.off,
            parent_off,
            Off::STRIKE,
        );
        fill(&mut self.distant_fg, &parent.distant_fg);
        fill(&mut self.extend, &parent.extend);
        fill(&mut self.hatch, &parent.hatch);
        fill(&mut self.graph, &parent.graph);
        fill(&mut self.icon, &parent.icon);
        fill(&mut self.pill, &parent.pill);
        fill(&mut self.block, &parent.block);
        fill(&mut self.pitch, &parent.pitch);
        fill(&mut self.highlight, &parent.highlight);
        self.height = match (self.height, parent.height) {
            (None, inherited) => inherited,
            (Some(Height::Relative(own)), Some(Height::Relative(inherited))) => {
                Some(Height::Relative(scale(own, inherited)))
            }
            (Some(Height::Relative(own)), Some(Height::Absolute(inherited))) => {
                Some(Height::Absolute(scale(own, inherited)))
            }
            (own, _) => own,
        };
    }
}

fn decorate<T>(own: Option<T>, below: Option<T>, off: bool) -> Option<T> {
    if off { None } else { own.or(below) }
}

fn scale(percent: u16, value: u16) -> u16 {
    u16::try_from(u32::from(percent) * u32::from(value) / 100).unwrap_or(u16::MAX)
}

type StackKey = (SmallVec<[FaceId; 4]>, FaceRemap);

#[derive(Debug)]
pub struct Realizer {
    epoch: u64,
    faces: Vec<Attrs>,
    fg: Rgba,
    bg: Rgba,
    /// The default face's absolute height in tenths of a point.
    height: u32,
    styles: Vec<Style>,
    /// Indexed by style id so merges can recover the original stacks.
    stacks: Vec<StackKey>,
    memo: FxHashMap<StackKey, StyleId>,
    /// Merged styles by the pair they merge (under, over).
    merges: FxHashMap<(StyleId, StyleId), StyleId>,
    /// Gap between adjacent rows' pills as a percentage of row height.
    pill_gap: u8,
    guard: Guard,
    table: RefCell<Option<Arc<StyleTable>>>,
}

impl Realizer {
    /// Index `specs` by face id with `default` at index 0.
    pub fn new(epoch: u64, specs: &[FaceSpec], palette: &FxHashMap<Arc<str>, Rgba>) -> Realizer {
        Realizer::guarded(epoch, specs, palette, Guard::default())
    }

    pub fn guarded(
        epoch: u64,
        specs: &[FaceSpec],
        palette: &FxHashMap<Arc<str>, Rgba>,
        guard: Guard,
    ) -> Realizer {
        let faces = resolve_all(specs, palette, &guard);
        let default = faces.first().cloned().unwrap_or_default();
        let fallback = StyleTable::default();
        let fallback = fallback.default_style();
        let height = match default.height {
            Some(Height::Absolute(tenths)) => u32::from(tenths),
            _ => DEFAULT_HEIGHT,
        };
        let mut realizer = Realizer {
            epoch,
            fg: default.fg.unwrap_or(fallback.fg),
            bg: default.bg.or(fallback.bg).unwrap_or(Rgba::rgb(0, 0, 0)),
            height,
            faces,
            styles: Vec::with_capacity(specs.len()),
            stacks: Vec::with_capacity(specs.len()),
            memo: FxHashMap::default(),
            merges: FxHashMap::default(),
            pill_gap: ned_display::PILL_GAP,
            guard,
            table: RefCell::new(None),
        };
        for i in 0..specs.len() {
            let face = FaceId(u32::try_from(i).unwrap_or(u32::MAX));
            let style = realizer.merge(&[face], &FaceRemap::default());
            let key: StackKey = (SmallVec::from_slice(&[face]), FaceRemap::default());
            realizer.styles.push(style);
            realizer.stacks.push(key.clone());
            realizer.memo.insert(key, StyleId(face.0));
        }
        realizer
    }

    #[must_use]
    pub fn with_pill_gap(mut self, gap: u8) -> Realizer {
        if self.pill_gap != gap {
            self.table.get_mut().take();
            self.pill_gap = gap;
        }
        self
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn background(&self) -> Rgba {
        self.bg
    }

    pub fn realize(&mut self, stack: &[FaceId], remap: &FaceRemap) -> StyleId {
        let key: StackKey = (SmallVec::from_slice(stack), remap.clone());
        if let Some(id) = self.memo.get(&key) {
            return *id;
        }
        let style = self.merge(stack, remap);
        let id = StyleId(u32::try_from(self.styles.len()).unwrap_or(u32::MAX));
        self.styles.push(style);
        self.stacks.push(key.clone());
        self.memo.insert(key, id);
        self.table.replace(None);
        id
    }

    /// Merge the original stacks so unspecified attributes show through. Use the upper stack's
    /// remap for both and fall back to `over` for an unknown id.
    pub fn merged(&mut self, under: StyleId, over: StyleId) -> StyleId {
        if under == over || under == StyleId::DEFAULT {
            return over;
        }
        if let Some(id) = self.merges.get(&(under, over)) {
            return *id;
        }
        let (Some(below), Some(above)) = (self.stack(under), self.stack(over)) else {
            return over;
        };
        let mut stack: SmallVec<[FaceId; 4]> = below.0.clone();
        stack.extend_from_slice(&above.0);
        let remap = above.1.clone();
        let id = self.realize(&stack, &remap);
        self.merges.insert((under, over), id);
        id
    }

    fn stack(&self, id: StyleId) -> Option<&StackKey> {
        usize::try_from(id.0).ok().and_then(|i| self.stacks.get(i))
    }

    pub fn table(&self) -> Arc<StyleTable> {
        Arc::clone(self.table.borrow_mut().get_or_insert_with(|| {
            Arc::new(StyleTable {
                epoch: self.epoch,
                styles: self.styles.clone().into_boxed_slice(),
                pill_gap: self.pill_gap,
            })
        }))
    }

    pub fn style(&self, id: StyleId) -> Option<&Style> {
        usize::try_from(id.0).ok().and_then(|i| self.styles.get(i))
    }

    pub fn extends(&self, id: FaceId) -> bool {
        self.faces.get(id.index()).and_then(|a| a.extend).unwrap_or(false)
    }

    pub fn unguarded(&self, id: FaceId) -> Style {
        self.merge_with(&[id], &FaceRemap::default(), false, LiteralColors::default())
    }

    fn merge(&self, stack: &[FaceId], remap: &FaceRemap) -> Style {
        self.merge_with(stack, remap, true, LiteralColors::default())
    }

    /// Paints a face over literal colours without interning a style for each colour pair.
    pub(crate) fn on_colors(&self, colors: LiteralColors, over: StyleId) -> LiteralColors {
        let Some((stack, remap)) = self.stack(over) else {
            return colors;
        };
        let style = self.merge_with(stack, remap, true, colors);
        // Blending, contrast and `distant_fg` depend on the literal background,
        // which the original style never saw.
        let sets_fg = stack.iter().any(|face| {
            self.faces
                .get(remap.map(*face).index())
                .is_some_and(|a| a.fg.is_some())
        });
        let kept = colors.fg.is_some() || sets_fg || style.fg != self.fg;
        LiteralColors {
            fg: kept.then_some(style.fg),
            bg: colors.bg.and(style.bg),
        }
    }

    fn merge_with(&self, stack: &[FaceId], remap: &FaceRemap, guarded: bool, colors: LiteralColors) -> Style {
        let mut bg = colors.bg;
        let mut fg = colors.fg.unwrap_or(self.fg);
        let mut weight = 400;
        let mut italic = false;
        let mut height = self.height;
        let mut underline = None;
        let mut boxed = None;
        let mut overline = None;
        let mut strike = None;
        let mut distant = None;
        let mut hatch = None;
        let mut graph = None;
        let mut icon = None;
        let mut pitch = None;
        // A pill (or a block) over `bg`, until a background covers it.
        let mut pill: Option<Rgba> = None;
        let mut block = false;
        let (mut on_highlight, mut pill_highlight) = (false, false);
        for face in stack {
            let Some(a) = self.faces.get(remap.map(*face).index()) else {
                continue;
            };
            if let Some(color) = a.bg {
                let color = blend(color, pill.or(bg).unwrap_or(self.bg));
                block = a.block == Some(true);
                let highlight = a.highlight == Some(true);
                if block || a.pill == Some(true) {
                    (pill, pill_highlight) = (Some(color), highlight);
                } else {
                    (bg, pill, on_highlight) = (Some(color), None, highlight);
                }
            }
            if let Some(color) = a.fg {
                fg = blend(color, pill.or(bg).unwrap_or(self.bg));
            }
            weight = a.weight.unwrap_or(weight);
            italic = a.italic.unwrap_or(italic);
            height = match a.height {
                Some(Height::Relative(percent)) => percent_of(height, u32::from(percent)),
                Some(Height::Absolute(tenths)) => u32::from(tenths),
                None => height,
            };
            underline = decorate(a.underline, underline, a.off.contains(Off::UNDERLINE));
            boxed = decorate(a.boxed, boxed, a.off.contains(Off::BOX));
            overline = decorate(a.overline, overline, a.off.contains(Off::OVERLINE));
            strike = decorate(a.strike, strike, a.off.contains(Off::STRIKE));
            distant = a.distant_fg.or(distant);
            hatch = a.hatch.or(hatch);
            graph = a.graph.or(graph);
            icon = a.icon.or(icon);
            pitch = a.pitch.or(pitch);
        }
        if let Some(distant) = distant
            && color_distance(fg, pill.or(bg).unwrap_or(self.bg)) < NEAR_SAME_COLOR
        {
            fg = distant;
        }
        let highlighted = if pill.is_some() {
            pill_highlight
        } else {
            on_highlight && bg.is_some()
        };
        if guarded && highlighted {
            fg = self
                .guard
                .on_highlight(fg, pill.or(bg).unwrap_or(self.bg), self.bg);
        }
        let paint = |p: Paint| match p {
            Paint::Fg => fg,
            Paint::Color(color) => color,
        };
        Style {
            fg,
            bg,
            weight,
            italic,
            size_pct: size_class(u64::from(height) * 100 / u64::from(self.height.max(1))),
            underline: underline.map(|(kind, p)| (kind, paint(p))),
            overline: overline.map(paint),
            strike: strike.map(paint),
            boxed: boxed.map(|(p, width)| (paint(p), width)),
            pill,
            flags: [
                (hatch, StyleFlags::HATCH),
                (graph, StyleFlags::GRAPH),
                (Some(block), StyleFlags::BLOCK),
                (Some(pitch == Some(Pitch::Variable)), StyleFlags::PROSE),
            ]
            .into_iter()
            .filter(|&(on, _)| on == Some(true))
            .fold(StyleFlags::empty(), |flags, (_, flag)| flags | flag),
            icon,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Walk {
    New,
    Open,
    Done,
}

/// Use an explicit stack for post-order traversal. User-defined inheritance chains can
/// exceed the core thread's stack.
fn resolve_all(specs: &[FaceSpec], palette: &FxHashMap<Arc<str>, Rgba>, guard: &Guard) -> Vec<Attrs> {
    let mut walk = vec![Walk::New; specs.len()];
    let mut done = vec![Attrs::default(); specs.len()];
    // (face index, number of parents already considered)
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for root in 0..specs.len() {
        if walk[root] != Walk::New {
            continue;
        }
        walk[root] = Walk::Open;
        stack.push((root, 0));
        while let Some((face, seen)) = stack.last_mut() {
            let face = *face;
            let parents = &specs[face].inherit;
            if let Some(parent) = parents.get(*seen) {
                *seen += 1;
                let p = parent.index();
                if walk.get(p) == Some(&Walk::New) {
                    walk[p] = Walk::Open;
                    stack.push((p, 0));
                }
                continue;
            }
            let mut attrs = Attrs::own(&specs[face], palette);
            if guard.is_highlight(FaceId(u32::try_from(face).unwrap_or(u32::MAX))) {
                attrs.highlight = Some(true);
            }
            for parent in parents {
                // A parent still open is an ancestor on the stack: the link closes a cycle.
                let p = parent.index();
                if walk.get(p) == Some(&Walk::Done) {
                    attrs.inherit(&done[p]);
                }
            }
            done[face] = attrs;
            walk[face] = Walk::Done;
            stack.pop();
        }
    }
    done
}

/// Saturate because relative heights stack without bound.
fn percent_of(value: u32, percent: u32) -> u32 {
    u32::try_from(u64::from(value) * u64::from(percent) / 100).unwrap_or(u32::MAX)
}

/// Resolves literal colours before decorations or the region cover any part of the span.
pub(crate) fn span_colors(colors: LiteralColors, background: Rgba) -> LiteralColors {
    let bg = colors.bg.map(|c| blend(c, background));
    let fg = colors.fg.map(|c| blend(c, bg.unwrap_or(background)));
    LiteralColors { fg, bg }
}

fn blend(top: Rgba, under: Rgba) -> Rgba {
    if top.a == u8::MAX {
        return top;
    }
    let a = u32::from(top.a);
    let mix = |t: u8, u: u8| ((u32::from(t) * a + u32::from(u) * (255 - a) + 127) / 255) as u8;
    Rgba::rgb(mix(top.r, under.r), mix(top.g, under.g), mix(top.b, under.b))
}

/// Riemersma's weighted metric on 16-bit channels.
fn color_distance(x: Rgba, y: Rgba) -> u64 {
    let wide = |c: u8| i64::from(c) * 257;
    let r_mean = (wide(x.r) + wide(y.r)) >> 9;
    let (r, g, b) = (
        wide(x.r) - wide(y.r),
        wide(x.g) - wide(y.g),
        wide(x.b) - wide(y.b),
    );
    let d = ((((2 * 65_536 + r_mean * 256) * r * r) >> 16)
        + 4 * g * g
        + (((2 * 65_536 + (255 - r_mean) * 256) * b * b) >> 16))
        >> 16;
    u64::try_from(d).unwrap_or(0)
}

fn size_class(percent: u64) -> u16 {
    let (smallest, largest) = ned_display::SIZE_CLASS_RANGE;
    let class = percent.saturating_add(5) / 10 * 10;
    u16::try_from(class.clamp(u64::from(smallest), u64::from(largest))).unwrap_or(100)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Rgba {
        Rgba::from_hex(text).expect("a colour")
    }

    fn palette() -> FxHashMap<Arc<str>, Rgba> {
        [
            ("fg", "#c8c8d5"),
            ("bg", "#181818"),
            ("bg-highlight", "#3e3b3c"),
            ("green", "#87bc61"),
        ]
        .into_iter()
        .map(|(k, v)| (Arc::from(k), hex(v)))
        .collect()
    }

    fn key(k: &str) -> Option<ColorRef> {
        Some(ColorRef::Palette(Arc::from(k)))
    }

    fn chain(len: usize, down: bool) -> Vec<FaceSpec> {
        let mut specs = vec![FaceSpec::default(); len];
        for (i, spec) in specs.iter_mut().enumerate().skip(1) {
            let parent = if down { i + 1 } else { i - 1 };
            if (1..len).contains(&parent) {
                spec.inherit = SmallVec::from_slice(&[FaceId(u32::try_from(parent).expect("small"))]);
            }
        }
        let root = if down { len - 1 } else { 1 };
        specs[root].fg = key("green");
        specs
    }

    #[test]
    fn deep_inheritance_resolves_without_recursion() {
        let len = 100_000;
        for down in [true, false] {
            let r = Realizer::new(1, &chain(len, down), &palette());
            let far = if down { 1 } else { len - 1 };
            assert_eq!(
                r.style(StyleId(u32::try_from(far).expect("small"))).map(|s| s.fg),
                Some(hex("#87bc61")),
                "the colour reached the other end of the chain"
            );
        }
    }
}
