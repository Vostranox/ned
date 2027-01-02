// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Theme TOML can be read before Lua runs. Mix derived colours only after merging
//! inherited palettes so a child's overrides also affect its parent's mixes.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::FaceId;
use ned_display::Rgba;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;

use super::spec::{FaceDesc, FaceEntry, FaceSpec};
use crate::command::def::{CmdError, CmdResult};
use crate::cx::{AsyncCx, Cx};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

pub const DEFAULT_THEME: &str = "gruber-material-dark-intense";

/// Refresh personal theme files before the configuration can select one.
#[derive(Clone, Copy)]
pub struct RefreshThemes(pub fn(&AsyncCx) -> LocalBoxFuture<'_, CmdResult>);

macro_rules! bundled {
    ($($name:literal),* $(,)?) => {
        [$(($name, include_str!(concat!("../../../../runtime/themes/", $name, ".toml")))),*]
    };
}

const BUILTINS: [(&str, &str); 20] = bundled![
    "gruber-material-dark-intense",
    "neutral",
    "gruber-material-dark",
    "gruber-darker",
    "solarized-dark",
    "solarized-light",
    "solarized-dark-minimal",
    "solarized-light-minimal",
    "dracula",
    "gruvbox-dark",
    "gruvbox-light",
    "nord",
    "catppuccin-mocha",
    "catppuccin-latte",
    "tokyo-night",
    "one-dark",
    "github-dark",
    "github-light",
    "modus-operandi",
    "modus-vivendi",
];

crate::declare_options! {
    /// The theme: a built-in one, or one the configuration defined (`ned.theme.define`).
    /// Read before the first frame; changing it re-realizes every face and redraws.
    pub UI_THEME: Arc<str> = "ui.theme", default Arc::from(DEFAULT_THEME), scopes GLOBAL,
        flags EARLY | PERSIST, apply apply_theme;
}

pub fn builtin(name: &str) -> Option<&'static str> {
    BUILTINS
        .iter()
        .find(|(builtin, _)| *builtin == name)
        .map(|(_, source)| *source)
}

pub fn builtin_names() -> impl Iterator<Item = &'static str> {
    BUILTINS.iter().map(|(name, _)| *name)
}

/// Whether a theme is dark or light: what terminals answer to colour-scheme queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeKind {
    #[default]
    Dark,
    Light,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedColor {
    pub key: Arc<str>,
    pub mix: [Arc<str>; 2],
    pub at: Arc<str>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThemeDef {
    pub file: Option<Arc<str>>,
    pub name: Arc<str>,
    pub kind: ThemeKind,
    /// Whether this theme or a parent merged into it specified `kind`.
    pub kind_given: bool,
    pub inherits: Option<Arc<str>>,
    pub palette: FxHashMap<Arc<str>, Rgba>,
    /// Mix in order so later colours can use earlier ones.
    pub derived: Vec<DerivedColor>,
    pub faces: Vec<(Arc<str>, FaceDesc)>,
    /// `theme.check` parses the `file:line:` prefix to locate skipped entries.
    pub warnings: Vec<String>,
}

impl ThemeDef {
    pub fn colours(&self, warnings: &mut Vec<String>) -> FxHashMap<Arc<str>, Rgba> {
        let mut palette = self.palette.clone();
        for derived in &self.derived {
            let [a, b] = &derived.mix;
            match (palette.get(a).copied(), palette.get(b).copied()) {
                (Some(x), Some(y)) => {
                    palette.insert(Arc::clone(&derived.key), mix(x, y));
                }
                _ => warnings.push(format!(
                    "{}: derived `{}`: unknown palette keys {a:?}, {b:?}",
                    derived.at, derived.key
                )),
            }
        }
        palette
    }

    /// A child replaces whole face specs. Replace derived colours in place to preserve mix order.
    /// A literal also overrides a parent mix with the same key.
    #[must_use]
    pub fn overlaid(mut self, child: ThemeDef) -> ThemeDef {
        self.name = child.name;
        if child.kind_given {
            self.kind = child.kind;
            self.kind_given = true;
        }
        self.inherits = child.inherits;
        self.derived.retain(|d| !child.palette.contains_key(&d.key));
        self.palette.extend(child.palette);
        for derived in child.derived {
            match self.derived.iter_mut().find(|d| d.key == derived.key) {
                Some(slot) => *slot = derived,
                None => self.derived.push(derived),
            }
        }
        // Indexed by name: a child theme may restyle hundreds of its parent's faces.
        let mut slots: FxHashMap<Arc<str>, usize> = self
            .faces
            .iter()
            .enumerate()
            .map(|(i, (name, _))| (Arc::clone(name), i))
            .collect();
        for (face, desc) in child.faces {
            match slots.get(&face).and_then(|&i| self.faces.get_mut(i)) {
                Some(slot) => slot.1 = desc,
                None => {
                    slots.insert(Arc::clone(&face), self.faces.len());
                    self.faces.push((face, desc));
                }
            }
        }
        self.warnings.extend(child.warnings);
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Theme {
    pub name: Arc<str>,
    pub kind: ThemeKind,
    pub palette: FxHashMap<Arc<str>, Rgba>,
    /// The specs it gives faces, by face id in ascending order.
    pub faces: Vec<(FaceId, FaceSpec)>,
}

impl Theme {
    pub fn spec(&self, id: FaceId) -> Option<&FaceSpec> {
        self.faces
            .binary_search_by_key(&id, |(face, _)| *face)
            .ok()
            .map(|i| &self.faces[i].1)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ThemeError(pub Arc<str>);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: String,
    kind: Option<String>,
    format: Option<u32>,
    inherits: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Derived {
    pub mix: [String; 2],
}

type SpannedPalette = BTreeMap<String, toml::Spanned<String>>;

type SpannedDerived = BTreeMap<String, toml::Spanned<Derived>>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    theme: Header,
    #[serde(default)]
    palette: SpannedPalette,
    #[serde(default)]
    derived: SpannedDerived,
    #[serde(default)]
    faces: BTreeMap<String, FaceEntry>,
    #[serde(default)]
    syntax: toml::Table,
}

/// Keep raw TOML values on the second pass so malformed faces can be skipped individually.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LenientThemeFile {
    theme: Header,
    #[serde(default)]
    palette: SpannedPalette,
    #[serde(default)]
    derived: SpannedDerived,
    #[serde(default)]
    faces: BTreeMap<String, toml::Spanned<toml::Value>>,
    #[serde(default)]
    syntax: toml::Table,
}

struct Lines<'s> {
    source: &'s str,
    breaks: OnceCell<Vec<usize>>,
}

impl<'s> Lines<'s> {
    fn new(source: &'s str) -> Self {
        Self {
            source,
            breaks: OnceCell::new(),
        }
    }

    fn of(&self, at: usize) -> usize {
        let breaks = self
            .breaks
            .get_or_init(|| self.source.match_indices('\n').map(|(i, _)| i).collect());
        breaks.partition_point(|&b| b < at) + 1
    }
}

/// `ned.theme.define` takes the name separately and puts `kind` and `inherits` at top level.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeTable {
    pub kind: Option<String>,
    pub inherits: Option<String>,
    #[serde(default)]
    pub palette: BTreeMap<String, String>,
    #[serde(default)]
    pub derived: BTreeMap<String, Derived>,
    #[serde(default)]
    pub faces: BTreeMap<String, FaceEntry>,
}

/// Malformed faces are skipped with warnings. Invalid structure or format rejects the theme.
pub fn parse(source: &str, file: &str) -> Result<ThemeDef, ThemeError> {
    let lines = Lines::new(source);
    let Ok(typed) = toml::from_str::<ThemeFile>(source) else {
        return parse_lenient(source, file, &lines);
    };
    let mut def = header(typed.theme, file)?;
    palette_from_file(&mut def, file, &lines, typed.palette, typed.derived);
    def.faces.reserve(typed.faces.len());
    for (name, entry) in typed.faces {
        match FaceDesc::parse(entry) {
            Ok(desc) => def.faces.push((Arc::from(name), desc)),
            // The typed pass lacks face locations. Reparse to report the offending line.
            Err(_) => return parse_lenient(source, file, &lines),
        }
    }
    syntax_faces(&mut def, file, typed.syntax);
    Ok(def)
}

fn parse_lenient(source: &str, file: &str, lines: &Lines<'_>) -> Result<ThemeDef, ThemeError> {
    let parsed: LenientThemeFile = toml::from_str(source).map_err(|err| {
        let line = err.span().map_or(0, |span| lines.of(span.start));
        ThemeError(Arc::from(format!("{file}:{line}: {}", err.message())))
    })?;
    let mut def = header(parsed.theme, file)?;
    palette_from_file(&mut def, file, lines, parsed.palette, parsed.derived);
    def.faces.reserve(parsed.faces.len());
    for (name, value) in parsed.faces {
        let start = value.span().start;
        match parse_face(value.into_inner()) {
            Ok(desc) => def.faces.push((Arc::from(name), desc)),
            Err(message) => def
                .warnings
                .push(format!("{file}:{}: face `{name}`: {message}", lines.of(start))),
        }
    }
    syntax_faces(&mut def, file, parsed.syntax);
    Ok(def)
}

fn parse_face(value: toml::Value) -> Result<FaceDesc, String> {
    let entry = FaceEntry::deserialize(value).map_err(|e| e.message().to_owned())?;
    FaceDesc::parse(entry)
}

/// A table named after an attribute may instead be a capture such as `markup.underline`.
/// Treat it as an attribute only if its contents match the attribute's table form.
const FACE_KEYS: [&str; 19] = [
    "fg",
    "bg",
    "distant_fg",
    "inherit",
    "weight",
    "slant",
    "underline",
    "height",
    "box",
    "extend",
    "strike",
    "overline",
    "family",
    "pitch",
    "hatch",
    "graph",
    "icon",
    "pill",
    "block",
];

fn is_attribute_table(key: &str, table: &toml::Table) -> bool {
    let entry = toml::Table::from_iter([(key.to_owned(), toml::Value::Table(table.clone()))]);
    FaceEntry::deserialize(toml::Value::Table(entry)).is_ok()
}

/// Quoted keys and nested tables can name the same capture. Reject duplicates so table
/// order cannot decide which face wins.
fn syntax_faces(def: &mut ThemeDef, file: &str, syntax: toml::Table) {
    let mut named: FxHashSet<Arc<str>> = def.faces.iter().map(|(name, _)| Arc::clone(name)).collect();
    let mut pending: Vec<(String, toml::Table)> = vec![(String::new(), syntax)];
    while let Some((prefix, table)) = pending.pop() {
        let mut attributes = toml::Table::new();
        for (key, value) in table {
            let name = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match value {
                toml::Value::Table(inner)
                    if !FACE_KEYS.contains(&key.as_str()) || !is_attribute_table(&key, &inner) =>
                {
                    pending.push((name, inner));
                }
                value if !prefix.is_empty() && FACE_KEYS.contains(&key.as_str()) => {
                    attributes.insert(key, value);
                }
                _ => def
                    .warnings
                    .push(format!("{file}: syntax face `{name}`: not a face's attributes")),
            }
        }
        if attributes.is_empty() {
            continue;
        }
        let name: Arc<str> = Arc::from(prefix.as_str());
        if !named.insert(Arc::clone(&name)) {
            def.warnings.push(format!(
                "{file}: syntax face `{prefix}`: named twice in the theme; this one is skipped"
            ));
            continue;
        }
        match parse_face(toml::Value::Table(attributes)) {
            Ok(desc) => def.faces.push((name, desc)),
            Err(message) => def
                .warnings
                .push(format!("{file}: syntax face `{prefix}`: {message}")),
        }
    }
}

/// Restore source order from the sorted table. A mix may depend on an earlier one.
fn palette_from_file(
    def: &mut ThemeDef,
    file: &str,
    lines: &Lines<'_>,
    palette: SpannedPalette,
    derived: SpannedDerived,
) {
    for (key, text) in palette {
        let start = text.span().start;
        match Rgba::from_hex(text.get_ref()) {
            Some(colour) => {
                def.palette.insert(Arc::from(key), colour);
            }
            None => def.warnings.push(format!(
                "{file}:{}: palette `{key}`: bad colour {:?}",
                lines.of(start),
                text.get_ref()
            )),
        }
    }
    let mut derived: Vec<(String, toml::Spanned<Derived>)> = derived.into_iter().collect();
    derived.sort_by_key(|(_, entry)| entry.span().start);
    def.derived = derived
        .into_iter()
        .map(|(key, entry)| {
            let at = format!("{file}:{}", lines.of(entry.span().start));
            derived_color(key, entry.into_inner(), &at)
        })
        .collect();
}

fn derived_color(key: String, entry: Derived, at: &str) -> DerivedColor {
    let [a, b] = entry.mix;
    DerivedColor {
        key: Arc::from(key),
        mix: [Arc::from(a), Arc::from(b)],
        at: Arc::from(at),
    }
}

fn header(theme: Header, file: &str) -> Result<ThemeDef, ThemeError> {
    if let Some(version) = theme.format
        && version != 1
    {
        return Err(ThemeError(Arc::from(format!(
            "{file}: theme format {version} is not supported"
        ))));
    }
    Ok(ThemeDef {
        file: Some(Arc::from(file)),
        name: Arc::from(theme.name),
        kind: kind(theme.kind.as_deref()),
        kind_given: theme.kind.is_some(),
        inherits: theme.inherits.map(Arc::from),
        ..ThemeDef::default()
    })
}

pub fn from_table(name: &str, table: ThemeTable) -> Result<ThemeDef, ThemeError> {
    let at = format!("theme {name}");
    let mut def = ThemeDef {
        name: Arc::from(name),
        kind: kind(table.kind.as_deref()),
        kind_given: table.kind.is_some(),
        inherits: table.inherits.map(Arc::from),
        ..ThemeDef::default()
    };
    for (key, text) in table.palette {
        match Rgba::from_hex(&text) {
            Some(colour) => {
                def.palette.insert(Arc::from(key), colour);
            }
            None => def
                .warnings
                .push(format!("{at}: palette `{key}`: bad colour {text:?}")),
        }
    }
    // Lua tables have no declaration order. Mix a key only after its local inputs.
    let mut waiting = table.derived;
    while !waiting.is_empty() {
        let ready: Vec<_> = waiting
            .iter()
            .filter(|(_, d)| d.mix.iter().all(|k| !waiting.contains_key(k)))
            .map(|(k, _)| k.clone())
            .collect();
        if ready.is_empty() {
            def.warnings.push(format!(
                "{at}: cyclic derived colours involving {}",
                waiting.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
            break;
        }
        for key in ready {
            if let Some(entry) = waiting.remove(&key) {
                def.derived.push(derived_color(key, entry, &at));
            }
        }
    }
    for (face, entry) in table.faces {
        let desc = FaceDesc::parse(entry)
            .map_err(|message| ThemeError(Arc::from(format!("theme {name}: face `{face}`: {message}"))))?;
        def.faces.push((Arc::from(face), desc));
    }
    Ok(def)
}

fn kind(text: Option<&str>) -> ThemeKind {
    match text {
        Some("light") => ThemeKind::Light,
        _ => ThemeKind::Dark,
    }
}

/// Theme mixes average sRGB channels directly, rounding down.
pub fn mix(a: Rgba, b: Rgba) -> Rgba {
    let avg = |x: u8, y: u8| ((u16::from(x) + u16::from(y)) / 2) as u8;
    Rgba {
        r: avg(a.r, b.r),
        g: avg(a.g, b.g),
        b: avg(a.b, b.b),
        a: avg(a.a, b.a),
    }
}

fn apply_theme(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let name = args.first().and_then(Value::as_str).unwrap_or(DEFAULT_THEME);
    super::switch_theme(cx.editor(), name).map_err(|err| CmdError::user(err.to_string()))?;
    Ok(Value::Nil)
}

pub const INDENT_GUIDE_FACE: &str = "indent-guide";

pub const INDENT_GUIDE_ACTIVE_FACE: &str = "indent-guide-active";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.face(INDENT_GUIDE_FACE, super::palette_face(Some("bg-highlight"), None));
    reg.face(
        INDENT_GUIDE_ACTIVE_FACE,
        super::palette_face(Some("bg-emphasis"), None),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_mixes_follow_dependencies_and_report_cycles() {
        let table: ThemeTable = toml::from_str(
            r##"
[palette]
white="#ffffff"
black="#000000"
[derived]
aa={mix=["zz","black"]}
zz={mix=["white","black"]}
loop={mix=["loop","black"]}
"##,
        )
        .unwrap();
        let def = from_table("mixes", table).unwrap();
        assert!(def.colours(&mut vec![]).contains_key("aa"));
        assert!(def.warnings.iter().any(|s| s.contains("cyclic")));
    }
}
