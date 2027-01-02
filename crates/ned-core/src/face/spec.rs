// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Unspecified attributes can come from inherited faces or lower faces in a stack.
//! An explicitly disabled decoration blocks both.

use std::fmt;
use std::sync::Arc;

use ned_base::{FaceId, UnitId};
use ned_display::{IconShape, Rgba, UnderlineKind};
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Unexpected, Visitor};
use smallvec::SmallVec;

use super::{Faces, invalidate};
use crate::editor::Editor;
use crate::registry::{OwnerClass, RegisterError, Registrar};

/// `strike = true` and `overline = true` use this sentinel. Palette keys cannot contain `:`.
pub const FOREGROUND: &str = ":foreground";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ColorRef {
    Rgba(Rgba),
    Palette(Arc<str>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Underline {
    pub kind: UnderlineKind,
    /// Its colour; the foreground when unspecified.
    pub color: Option<ColorRef>,
}

/// A font weight (400 regular, 700 bold).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Weight(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slant {
    Normal,
    Italic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pitch {
    Fixed,
    /// Proportional only in prose layout. Elsewhere the text stays on the grid.
    Variable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Height {
    /// In tenths of a point.
    Absolute(u16),
    /// In percent of the inherited height.
    Relative(u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BoxSpec {
    /// Its colour; the foreground when unspecified.
    pub color: Option<ColorRef>,
    /// Its line width in pixels.
    pub width: u8,
}

bitflags::bitflags! {
    /// A disabled decoration has no value in the spec. Its bit distinguishes it from an unset one.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Off: u8 {
        const UNDERLINE = 1;
        const BOX = 1 << 1;
        const OVERLINE = 1 << 2;
        const STRIKE = 1 << 3;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct FaceSpec {
    pub fg: Option<ColorRef>,
    pub bg: Option<ColorRef>,
    pub underline: Option<Underline>,
    pub weight: Option<Weight>,
    pub slant: Option<Slant>,
    pub pitch: Option<Pitch>,
    pub height: Option<Height>,
    /// Faces inherited from, in order.
    pub inherit: SmallVec<[FaceId; 2]>,
    /// Whether the background extends to the edge of the text area.
    pub extend: Option<bool>,
    pub boxed: Option<BoxSpec>,
    pub overline: Option<ColorRef>,
    pub strike: Option<ColorRef>,
    /// A foreground used when the regular one is too close to the background.
    pub distant_fg: Option<ColorRef>,
    /// Text frontends show the background alone.
    pub hatch: Option<bool>,
    /// Graph nodes use U+0329 for the stem to the row below. Text frontends show the characters.
    pub graph: Option<bool>,
    /// Each character is a fallback for the icon drawn in its cell.
    pub icon: Option<IconShape>,
    /// A pill leaves the background visible around it. A higher background covers it.
    pub pill: Option<bool>,
    /// Like a pill, but drawn separately over each cell.
    pub block: Option<bool>,
    pub off: Off,
}

impl FaceSpec {
    /// A nonempty inheritance list replaces the entire previous list.
    #[must_use]
    pub fn under(&self, over: &FaceSpec) -> FaceSpec {
        fn pick<T: Clone>(over: &Option<T>, under: &Option<T>) -> Option<T> {
            over.clone().or_else(|| under.clone())
        }
        // A decoration `over` turns on or off replaces this spec's, its off bit included.
        let mut off = over.off;
        for (which, over_on) in [
            (Off::UNDERLINE, over.underline.is_some()),
            (Off::BOX, over.boxed.is_some()),
            (Off::OVERLINE, over.overline.is_some()),
            (Off::STRIKE, over.strike.is_some()),
        ] {
            if !over_on && !over.off.contains(which) {
                off |= self.off & which;
            }
        }
        FaceSpec {
            fg: pick(&over.fg, &self.fg),
            bg: pick(&over.bg, &self.bg),
            underline: pick_on(
                over.underline.as_ref(),
                self.underline.as_ref(),
                over.off,
                Off::UNDERLINE,
            ),
            weight: over.weight.or(self.weight),
            slant: over.slant.or(self.slant),
            pitch: over.pitch.or(self.pitch),
            height: over.height.or(self.height),
            inherit: if over.inherit.is_empty() {
                self.inherit.clone()
            } else {
                over.inherit.clone()
            },
            extend: over.extend.or(self.extend),
            boxed: pick_on(over.boxed.as_ref(), self.boxed.as_ref(), over.off, Off::BOX),
            overline: pick_on(
                over.overline.as_ref(),
                self.overline.as_ref(),
                over.off,
                Off::OVERLINE,
            ),
            strike: pick_on(over.strike.as_ref(), self.strike.as_ref(), over.off, Off::STRIKE),
            distant_fg: pick(&over.distant_fg, &self.distant_fg),
            hatch: over.hatch.or(self.hatch),
            graph: over.graph.or(self.graph),
            icon: over.icon.or(self.icon),
            pill: over.pill.or(self.pill),
            block: over.block.or(self.block),
            off,
        }
    }
}

fn pick_on<T: Clone>(over: Option<&T>, under: Option<&T>, over_off: Off, which: Off) -> Option<T> {
    match over {
        Some(value) => Some(value.clone()),
        None if over_off.contains(which) => None,
        None => under.cloned(),
    }
}

/// Theme colours are `#rrggbb`, `#rrggbbaa` (alpha last) or palette keys.
pub fn parse_color(text: &str) -> Option<ColorRef> {
    if text.starts_with('#') {
        return Rgba::from_hex(text).map(ColorRef::Rgba);
    }
    let key = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    key.then(|| ColorRef::Palette(Arc::from(text)))
}

// Avoid buffering and retrying serde's untagged variants. The default theme has a 1 ms
// parsing budget before the first frame.
macro_rules! deserialize_by_shape {
    ($entry:ty, $visitor:ident) => {
        impl<'de> Deserialize<'de> for $entry {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_any($visitor)
            }
        }
    };
}

#[derive(Clone, Debug, PartialEq)]
pub enum Names {
    One(String),
    /// Earlier parents take precedence for each unspecified attribute.
    Many(Vec<String>),
}

struct NamesVisitor;

impl<'de> Visitor<'de> for NamesVisitor {
    type Value = Names;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a face name or a list of face names")
    }

    fn visit_str<E: de::Error>(self, name: &str) -> Result<Names, E> {
        Ok(Names::One(name.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Names, A::Error> {
        let mut names = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(name) = seq.next_element()? {
            names.push(name);
        }
        Ok(Names::Many(names))
    }
}

deserialize_by_shape!(Names, NamesVisitor);

#[derive(Clone, Debug, PartialEq)]
pub enum WeightEntry {
    Number(u16),
    Name(String),
}

struct WeightVisitor;

impl<'de> Visitor<'de> for WeightVisitor {
    type Value = WeightEntry;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a weight: a name such as \"bold\", or a number from 1 to 1000")
    }

    fn visit_i64<E: de::Error>(self, n: i64) -> Result<WeightEntry, E> {
        u16::try_from(n)
            .ok()
            .filter(|n| (1..=1000).contains(n))
            .map(WeightEntry::Number)
            .ok_or_else(|| E::invalid_value(Unexpected::Signed(n), &self))
    }

    fn visit_u64<E: de::Error>(self, n: u64) -> Result<WeightEntry, E> {
        u16::try_from(n)
            .ok()
            .filter(|n| (1..=1000).contains(n))
            .map(WeightEntry::Number)
            .ok_or_else(|| E::invalid_value(Unexpected::Unsigned(n), &self))
    }

    /// LuaJIT's numbers are floats: a whole one is a weight.
    fn visit_f64<E: de::Error>(self, n: f64) -> Result<WeightEntry, E> {
        let whole = n.fract() == 0.0 && (1.0..=1000.0).contains(&n);
        if whole {
            Ok(WeightEntry::Number(n as u16))
        } else {
            Err(E::invalid_value(Unexpected::Float(n), &self))
        }
    }

    fn visit_str<E: de::Error>(self, name: &str) -> Result<WeightEntry, E> {
        Ok(WeightEntry::Name(name.to_owned()))
    }
}

deserialize_by_shape!(WeightEntry, WeightVisitor);

#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    On(bool),
    Color(String),
}

struct MarkVisitor;

impl<'de> Visitor<'de> for MarkVisitor {
    type Value = Mark;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("true, false or a colour")
    }

    fn visit_bool<E: de::Error>(self, on: bool) -> Result<Mark, E> {
        Ok(Mark::On(on))
    }

    fn visit_str<E: de::Error>(self, color: &str) -> Result<Mark, E> {
        Ok(Mark::Color(color.to_owned()))
    }
}

deserialize_by_shape!(Mark, MarkVisitor);

#[derive(Clone, Debug, PartialEq)]
pub enum UnderlineEntry {
    On(bool),
    Color(String),
    Styled {
        style: Option<String>,
        color: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StyledUnderline {
    style: Option<String>,
    color: Option<String>,
}

struct UnderlineVisitor;

impl<'de> Visitor<'de> for UnderlineVisitor {
    type Value = UnderlineEntry;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("true, false, a colour or a table {style, color}")
    }

    fn visit_bool<E: de::Error>(self, on: bool) -> Result<UnderlineEntry, E> {
        Ok(UnderlineEntry::On(on))
    }

    fn visit_str<E: de::Error>(self, color: &str) -> Result<UnderlineEntry, E> {
        Ok(UnderlineEntry::Color(color.to_owned()))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<UnderlineEntry, A::Error> {
        let StyledUnderline { style, color } = StyledUnderline::deserialize(MapAccessDeserializer::new(map))?;
        Ok(UnderlineEntry::Styled { style, color })
    }
}

deserialize_by_shape!(UnderlineEntry, UnderlineVisitor);

#[derive(Clone, Debug, PartialEq)]
pub enum BoxEntry {
    On(bool),
    /// Negative widths count by magnitude.
    Spec {
        width: Option<i64>,
        color: Option<String>,
        /// The box style, accepted and ignored.
        style: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoxTable {
    width: Option<i64>,
    color: Option<String>,
    style: Option<String>,
}

struct BoxVisitor;

impl<'de> Visitor<'de> for BoxVisitor {
    type Value = BoxEntry;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("true, false or a table {width, color, style}")
    }

    fn visit_bool<E: de::Error>(self, on: bool) -> Result<BoxEntry, E> {
        Ok(BoxEntry::On(on))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<BoxEntry, A::Error> {
        let BoxTable { width, color, style } = BoxTable::deserialize(MapAccessDeserializer::new(map))?;
        Ok(BoxEntry::Spec { width, color, style })
    }
}

deserialize_by_shape!(BoxEntry, BoxVisitor);

/// A height: relative as a float (`0.9`), absolute in tenths of a point as an integer (`105`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HeightEntry {
    Absolute(i64),
    Relative(f64),
}

struct HeightVisitor;

impl<'de> Visitor<'de> for HeightVisitor {
    type Value = HeightEntry;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a factor such as 0.9, or tenths of a point such as 105")
    }

    fn visit_i64<E: de::Error>(self, tenths: i64) -> Result<HeightEntry, E> {
        Ok(HeightEntry::Absolute(tenths))
    }

    fn visit_u64<E: de::Error>(self, tenths: u64) -> Result<HeightEntry, E> {
        Ok(HeightEntry::Absolute(i64::try_from(tenths).unwrap_or(i64::MAX)))
    }

    fn visit_f64<E: de::Error>(self, factor: f64) -> Result<HeightEntry, E> {
        Ok(HeightEntry::Relative(factor))
    }
}

deserialize_by_shape!(HeightEntry, HeightVisitor);

/// The string `"unspecified"` leaves a colour unset.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaceEntry {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub distant_fg: Option<String>,
    pub inherit: Option<Names>,
    pub weight: Option<WeightEntry>,
    pub slant: Option<String>,
    pub underline: Option<UnderlineEntry>,
    pub height: Option<HeightEntry>,
    #[serde(rename = "box")]
    pub boxed: Option<BoxEntry>,
    pub extend: Option<bool>,
    pub strike: Option<Mark>,
    pub overline: Option<Mark>,
    /// Parsed only to report an error. Faces choose between configured families via `pitch`.
    pub family: Option<String>,
    pub pitch: Option<String>,
    pub hatch: Option<bool>,
    pub graph: Option<bool>,
    pub icon: Option<String>,
    pub pill: Option<bool>,
    pub block: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FaceDesc {
    /// The attributes; `inherit` is empty until [`FaceDesc::bind`].
    pub spec: FaceSpec,
    pub inherit: SmallVec<[Arc<str>; 2]>,
}

impl FaceDesc {
    pub fn parse(entry: FaceEntry) -> Result<FaceDesc, String> {
        if entry.family.is_some() {
            return Err(
                "family: a face cannot choose a font family; set font.family or font.prose_family, and \
                 pitch = \"variable\" for the prose font"
                    .to_owned(),
            );
        }
        let mut off = Off::empty();
        off.set(
            Off::UNDERLINE,
            matches!(entry.underline, Some(UnderlineEntry::On(false))),
        );
        off.set(Off::BOX, matches!(entry.boxed, Some(BoxEntry::On(false))));
        off.set(Off::OVERLINE, matches!(entry.overline, Some(Mark::On(false))));
        off.set(Off::STRIKE, matches!(entry.strike, Some(Mark::On(false))));
        let inherit = match entry.inherit {
            None => SmallVec::new(),
            Some(Names::One(name)) => SmallVec::from_iter([Arc::from(name)]),
            Some(Names::Many(names)) => names.into_iter().map(Arc::from).collect(),
        };
        let spec = FaceSpec {
            fg: entry_color("fg", entry.fg)?,
            bg: entry_color("bg", entry.bg)?,
            distant_fg: entry_color("distant_fg", entry.distant_fg)?,
            weight: entry.weight.map(weight).transpose()?,
            slant: entry.slant.as_deref().map(slant).transpose()?,
            underline: entry.underline.map(underline).transpose()?.flatten(),
            height: entry.height.map(height).transpose()?,
            boxed: entry.boxed.map(boxed).transpose()?.flatten(),
            extend: entry.extend,
            strike: entry.strike.map(|m| mark("strike", m)).transpose()?.flatten(),
            overline: entry.overline.map(|m| mark("overline", m)).transpose()?.flatten(),
            pitch: entry.pitch.as_deref().map(pitch).transpose()?,
            hatch: entry.hatch,
            graph: entry.graph,
            icon: entry
                .icon
                .as_deref()
                .map(|name| IconShape::of_name(name).ok_or_else(|| format!("icon: unknown icon {name:?}")))
                .transpose()?,
            pill: entry.pill,
            block: entry.block,
            inherit: SmallVec::new(),
            off,
        };
        Ok(FaceDesc { spec, inherit })
    }

    pub fn bind(self, mut id_of: impl FnMut(&str) -> FaceId) -> FaceSpec {
        FaceSpec {
            inherit: self.inherit.iter().map(|name| id_of(name)).collect(),
            ..self.spec
        }
    }
}

fn entry_color(field: &str, text: Option<String>) -> Result<Option<ColorRef>, String> {
    match text.as_deref() {
        None | Some("unspecified") => Ok(None),
        Some(text) => parse_color(text)
            .map(Some)
            .ok_or_else(|| format!("{field}: bad colour {text:?}")),
    }
}

fn weight(entry: WeightEntry) -> Result<Weight, String> {
    match entry {
        WeightEntry::Number(n) => Ok(Weight(n)),
        WeightEntry::Name(name) => {
            let n = match name.as_str() {
                "thin" => 100,
                "extra-light" | "extralight" => 200,
                "light" => 300,
                "normal" | "regular" => 400,
                "medium" => 500,
                "semi-bold" | "semibold" => 600,
                "bold" => 700,
                "extra-bold" | "extrabold" => 800,
                "black" | "heavy" => 900,
                other => return Err(format!("weight: unknown weight {other:?}")),
            };
            Ok(Weight(n))
        }
    }
}

fn pitch(name: &str) -> Result<Pitch, String> {
    match name {
        "variable" => Ok(Pitch::Variable),
        "fixed" => Ok(Pitch::Fixed),
        other => Err(format!("pitch: unknown pitch {other:?} (`variable` or `fixed`)")),
    }
}

fn slant(name: &str) -> Result<Slant, String> {
    match name {
        "normal" | "roman" => Ok(Slant::Normal),
        "italic" | "oblique" => Ok(Slant::Italic),
        other => Err(format!("slant: unknown slant {other:?}")),
    }
}

fn underline(entry: UnderlineEntry) -> Result<Option<Underline>, String> {
    let line = |kind, color: Option<String>| -> Result<Option<Underline>, String> {
        let color = entry_color("underline", color)?;
        Ok(Some(Underline { kind, color }))
    };
    match entry {
        UnderlineEntry::On(false) => Ok(None),
        UnderlineEntry::On(true) => line(UnderlineKind::Line, None),
        UnderlineEntry::Color(color) => line(UnderlineKind::Line, Some(color)),
        UnderlineEntry::Styled { style, color } => {
            let kind = match style.as_deref().unwrap_or("line") {
                "line" => UnderlineKind::Line,
                "wave" => UnderlineKind::Wave,
                "double" | "double-line" => UnderlineKind::Double,
                "dots" | "dotted" => UnderlineKind::Dotted,
                "dashes" | "dashed" => UnderlineKind::Dashed,
                other => return Err(format!("underline: unknown style {other:?}")),
            };
            line(kind, color)
        }
    }
}

fn height(entry: HeightEntry) -> Result<Height, String> {
    match entry {
        HeightEntry::Absolute(tenths) => u16::try_from(tenths)
            .ok()
            .filter(|t| *t > 0)
            .map(Height::Absolute)
            .ok_or_else(|| format!("height: bad height {tenths}")),
        HeightEntry::Relative(factor) if factor > 0.0 && factor <= 10.0 => {
            Ok(Height::Relative((factor * 100.0).round() as u16))
        }
        HeightEntry::Relative(factor) => Err(format!("height: bad factor {factor}")),
    }
}

fn boxed(entry: BoxEntry) -> Result<Option<BoxSpec>, String> {
    match entry {
        BoxEntry::On(false) => Ok(None),
        BoxEntry::On(true) => Ok(Some(BoxSpec {
            color: None,
            width: 1,
        })),
        BoxEntry::Spec { width, color, .. } => {
            let color = entry_color("box", color)?;
            let width = u8::try_from(width.unwrap_or(1).unsigned_abs()).unwrap_or(u8::MAX);
            Ok(Some(BoxSpec { color, width }))
        }
    }
}

fn mark(field: &str, entry: Mark) -> Result<Option<ColorRef>, String> {
    match entry {
        Mark::On(false) => Ok(None),
        Mark::On(true) => Ok(Some(ColorRef::Palette(Arc::from(FOREGROUND)))),
        Mark::Color(text) if text == "unspecified" => Ok(None),
        Mark::Color(text) => parse_color(&text)
            .map(Some)
            .ok_or_else(|| format!("{field}: bad colour {text:?}")),
    }
}

/// The highest owner class wins. An unowned spec is built in and survives rollback.
pub(super) type ClassSlots = [Option<(FaceSpec, Option<UnitId>)>; 4];

fn slot_index(class: OwnerClass) -> usize {
    match class {
        OwnerClass::Base => 0,
        OwnerClass::Scheme => 1,
        OwnerClass::Package => 2,
        OwnerClass::User => 3,
    }
}

/// Rollback restores a previous spec only if its unit is still live.
pub(crate) fn register(reg: &mut Registrar<'_>, name: &str, s: FaceSpec) -> FaceId {
    let (class, unit) = (reg.class(), reg.unit());
    let ed = reg.editor();
    let (id, created) = match ed.reg.faces.id(name) {
        Some(id) => (id, false),
        None => (super::ensure_face(ed, name), true),
    };
    let previous = slots(ed, id, created)[slot_index(class)].replace((s, Some(unit)));
    settle(ed, id);
    let name: Arc<str> = Arc::from(name);
    reg.record(move |cx| {
        let ed = cx.editor();
        let held = |slots: &ClassSlots| {
            slots[slot_index(class)]
                .as_ref()
                .is_some_and(|(_, owner)| *owner == Some(unit))
        };
        if !ed
            .ext
            .get::<Faces>()
            .and_then(|f| f.slots.get(&id))
            .is_some_and(held)
        {
            return;
        }
        let previous =
            previous.filter(|(_, owner)| owner.is_none_or(|o| o == unit || ed.units.get(o).is_some()));
        let slots = slots(ed, id, false);
        slots[slot_index(class)] = previous;
        let empty = slots.iter().all(Option::is_none);
        // A pre-existing face always has its unowned base slot.
        if empty {
            ed.reg.faces.forget(&name, id);
        }
        settle(ed, id);
    });
    id
}

/// Seed the base slot from the existing spec for built-in faces and faces created by a theme.
fn slots(ed: &mut Editor, id: FaceId, created: bool) -> &mut ClassSlots {
    let Editor { reg, ext, .. } = ed;
    let faces = ext.get_or_default::<Faces>();
    faces.slots.entry(id).or_insert_with(|| {
        let mut slots = ClassSlots::default();
        if !created {
            slots[0] = reg.faces.get(id).map(|spec| (spec.clone(), None));
        }
        slots
    })
}

fn settle(ed: &mut Editor, id: FaceId) {
    let spec = super::faces(ed)
        .slots
        .get(&id)
        .and_then(|slots| slots.iter().rev().flatten().next())
        .map(|(spec, _)| spec.clone())
        .unwrap_or_default();
    if let Some(slot) = ed.reg.faces.get_mut(id) {
        *slot = spec;
    }
    invalidate(ed);
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(toml: &str) -> FaceEntry {
        toml::from_str(toml).expect("a face entry")
    }

    #[test]
    fn entries_parse_every_attribute_themes_use() {
        let desc = FaceDesc::parse(entry(
            r#"fg = "magenta"
               bg = "unspecified"
               weight = "bold"
               slant = "italic"
               inherit = ["region", "match"]
               underline = { style = "wave", color = "red" }
               height = 0.9
               box = { width = -1, color = "bg-highlight" }
               extend = true
               strike = true"#,
        ))
        .expect("a face");
        let spec = &desc.spec;
        assert_eq!(spec.fg, Some(ColorRef::Palette(Arc::from("magenta"))));
        assert_eq!(spec.bg, None, "unspecified");
        assert_eq!(spec.weight, Some(Weight(700)));
        assert_eq!(spec.slant, Some(Slant::Italic));
        assert_eq!(desc.inherit.as_slice(), [Arc::from("region"), Arc::from("match")]);
        assert_eq!(
            spec.underline,
            Some(Underline {
                kind: UnderlineKind::Wave,
                color: Some(ColorRef::Palette(Arc::from("red")))
            })
        );
        assert_eq!(spec.height, Some(Height::Relative(90)));
        assert_eq!(
            spec.boxed,
            Some(BoxSpec {
                color: Some(ColorRef::Palette(Arc::from("bg-highlight"))),
                width: 1
            })
        );
        assert_eq!(spec.extend, Some(true));
        assert_eq!(spec.strike, Some(ColorRef::Palette(Arc::from(FOREGROUND))));
        assert_eq!(
            FaceDesc::parse(entry("underline = true")).map(|d| d.spec.underline.map(|u| u.kind)),
            Ok(Some(UnderlineKind::Line))
        );
        assert_eq!(
            FaceDesc::parse(entry("height = 105")).map(|d| d.spec.height),
            Ok(Some(Height::Absolute(105)))
        );
    }
}
