// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Theme checks use the merged palette. If a parent is missing, still report local errors
//! and unknown faces.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use futures_util::future::LocalBoxFuture;
use ned_display::Rgba;
use ned_platform::dirs::Dirs;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;

use super::contrast::{contrast_ratio, oklab};
use super::spec::{ColorRef, FOREGROUND, FaceDesc, FaceSpec};
use super::theme::{self, ThemeDef};
use super::{Faces, builtin_file, builtin_source, find_builtin, find_theme, parse_builtin};
use crate::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdResult, CommandDef, Handler, Invocation, SourceSpec,
};
use crate::cx::AsyncCx;
use crate::editor::Editor;
use crate::files::visit::{abbreviate, resolve_path};
use crate::prompt::annotation::Field;
use crate::prompt::{Asker, ask_with_default};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

pub const UI_ROLES: [&str; 7] = ["bg", "bg-alt", "fg", "fg-dim", "accent", "selection", "cursor"];

pub const HUE_ROLES: [&str; 7] = ["red", "orange", "yellow", "green", "cyan", "blue", "magenta"];

/// In `neutral`, `parameter` defaults to `variable`.
pub const SYNTAX_ROLES: [&str; 13] = [
    "keyword",
    "function",
    "type",
    "string",
    "number",
    "constant",
    "comment",
    "variable",
    "parameter",
    "property",
    "operator",
    "punctuation",
    "macro",
];

pub const DIFF_ROLES: [&str; 6] = [
    "diff-added",
    "diff-removed",
    "diff-changed",
    "diff-added-bg",
    "diff-removed-bg",
    "diff-changed-bg",
];

/// The terminal's sixteen colours, ANSI 0–15 in order.
pub const ANSI_ROLES: [&str; 16] = [
    "ansi-black",
    "ansi-red",
    "ansi-green",
    "ansi-yellow",
    "ansi-blue",
    "ansi-magenta",
    "ansi-cyan",
    "ansi-white",
    "ansi-bright-black",
    "ansi-bright-red",
    "ansi-bright-green",
    "ansi-bright-yellow",
    "ansi-bright-blue",
    "ansi-bright-magenta",
    "ansi-bright-cyan",
    "ansi-bright-white",
];

/// The terminal and the faces in `neutral` rely on these palette keys.
pub fn roles() -> impl Iterator<Item = &'static str> {
    UI_ROLES
        .into_iter()
        .chain(HUE_ROLES)
        .chain(SYNTAX_ROLES)
        .chain(DIFF_ROLES)
        .chain(ANSI_ROLES)
}

/// Themes often dim comments on purpose, so skip them here.
pub const TEXT_FACES: [&str; 12] = [
    "default",
    "region",
    "syntax-keyword",
    "syntax-function-name",
    "syntax-type",
    "syntax-string",
    "syntax-number",
    "syntax-constant",
    "syntax-variable-name",
    "syntax-property-name",
    "syntax-operator",
    "syntax-preprocessor",
];

pub const VARIABLE_FACES: [&str; 3] = ["syntax-variable-name", "syntax-variable-use", "variable"];

/// WCAG 2 AA for normal text.
pub const MIN_CONTRAST: f64 = 4.5;

/// Oklab distance, with black and white one unit apart.
pub const MIN_HIGHLIGHT: f64 = 0.03;

/// Minimum Oklab distance from the background for the current choice and marked rows.
pub const MIN_CHOICE: f64 = 0.06;

/// Inactive windows use a fainter highlight for the current line.
pub const MIN_OTHER_WINDOW: f64 = 0.02;

/// Each highlight, the face beneath it and the minimum distance between their backgrounds.
/// Check the prompt's current row against both the echo area and the floating card.
pub const HIGHLIGHTS: [(&str, &str, f64); 15] = [
    ("completion-current", "default", MIN_CHOICE),
    ("completion-current", "completion-popup", MIN_CHOICE),
    ("completion-popup-current", "completion-popup", MIN_CHOICE),
    ("dir-flagged-line", "default", MIN_CHOICE),
    ("dir-marked-line", "default", MIN_CHOICE),
    ("dir-mark-1-line", "default", MIN_CHOICE),
    ("dir-mark-2-line", "default", MIN_CHOICE),
    ("dir-mark-3-line", "default", MIN_CHOICE),
    ("list-table-flagged-line", "default", MIN_CHOICE),
    ("list-table-marked-line", "default", MIN_CHOICE),
    ("git-marked-line", "default", MIN_CHOICE),
    ("region", "default", MIN_HIGHLIGHT),
    ("hl-line", "default", MIN_HIGHLIGHT),
    ("dir-hl-line", "default", MIN_HIGHLIGHT),
    ("dir-hl-line-inactive", "default", MIN_OTHER_WINDOW),
];

pub const DIR_MARKS: [&str; 5] = [
    "dir-flagged-line",
    "dir-marked-line",
    "dir-mark-1-line",
    "dir-mark-2-line",
    "dir-mark-3-line",
];

/// In dir a mark covers the current line tint and must stand out against it in both
/// selected and inactive windows.
pub const HIGHLIGHTS_BESIDE: [(&str, &[&str]); 3] = [
    ("region", &["hl-line", "dir-hl-line"]),
    ("dir-hl-line", &DIR_MARKS),
    ("dir-hl-line-inactive", &DIR_MARKS),
];

pub const MARK_SETS: [&[&str]; 2] = [&DIR_MARKS, &["list-table-flagged-line", "list-table-marked-line"]];

/// Themes may omit the background for `hl-line`, which the editor does not draw.
pub const UNSET_HIGHLIGHTS: [&str; 1] = ["hl-line"];

/// Each row's text face, highlight and underlying surface.
pub const PROMPT_ROWS: [(&str, &str, &str); 4] = [
    ("default", "completion-current", "default"),
    ("completion-popup", "completion-current", "completion-popup"),
    ("completion-popup", "completion-popup", "default"),
    (
        "completion-popup-current",
        "completion-popup-current",
        "completion-popup",
    ),
];

pub const MATCH_FACES: [&str; 4] = [
    "completion-match-0",
    "completion-match-1",
    "completion-match-2",
    "completion-match-3",
];

pub const TINTED_LINES: [&str; 8] = [
    "dir-hl-line",
    "dir-flagged-line",
    "dir-marked-line",
    "dir-mark-1-line",
    "dir-mark-2-line",
    "dir-mark-3-line",
    "list-table-flagged-line",
    "list-table-marked-line",
];

/// Use the WCAG 2 large-text threshold because highlights retain the theme's text colour.
pub const MIN_READ_ON: f64 = 3.0;

pub const CHECK: &str = "theme.check";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Level {
    Error,
    Warning,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warning => "warning",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// One-based when known.
    pub line: Option<usize>,
    pub level: Level,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub file: Arc<str>,
    pub theme: Option<Arc<str>>,
    pub findings: Vec<Finding>,
}

impl Report {
    fn new(file: &str) -> Report {
        Report {
            file: Arc::from(file),
            theme: None,
            findings: Vec::new(),
        }
    }

    fn add(&mut self, line: Option<usize>, level: Level, message: String) {
        self.findings.push(Finding { line, level, message });
    }

    pub fn passes(&self) -> bool {
        self.count(Level::Error) == 0
    }

    pub fn count(&self, level: Level) -> usize {
        self.findings.iter().filter(|f| f.level == level).count()
    }

    pub fn lines(&self) -> Vec<String> {
        self.findings
            .iter()
            .map(|f| match f.line {
                Some(line) => format!("{}:{line}: {}: {}", self.file, f.level.name(), f.message),
                None => format!("{}: {}: {}", self.file, f.level.name(), f.message),
            })
            .collect()
    }

    pub fn summary(&self) -> String {
        let name = self.theme.as_deref().unwrap_or(&self.file);
        let plural = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
        match (self.count(Level::Error), self.count(Level::Warning)) {
            (0, 0) => format!("Theme {name}: no problems"),
            (0, w) => format!("Theme {name}: {} (see Messages)", plural(w, "warning")),
            (e, 0) => format!("Theme {name}: {} (see Messages)", plural(e, "error")),
            (e, w) => format!(
                "Theme {name}: {}, {} (see Messages)",
                plural(e, "error"),
                plural(w, "warning")
            ),
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for line in self.lines() {
            writeln!(f, "{line}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct Places {
    theme: Option<usize>,
    palette_table: Option<usize>,
    inherits: Option<usize>,
    kind: Option<(usize, String)>,
    palette: FxHashMap<String, usize>,
    derived: FxHashMap<String, usize>,
    faces: FxHashMap<String, usize>,
    syntax: FxHashMap<String, usize>,
}

#[derive(Deserialize)]
struct Spanned {
    theme: Option<SpannedHeader>,
    #[serde(default)]
    palette: BTreeMap<String, toml::Spanned<toml::Value>>,
    #[serde(default)]
    derived: BTreeMap<String, toml::Spanned<toml::Value>>,
    #[serde(default)]
    faces: BTreeMap<String, toml::Spanned<toml::Value>>,
}

#[derive(Deserialize)]
struct SpannedHeader {
    inherits: Option<toml::Spanned<String>>,
    kind: Option<toml::Spanned<String>>,
}

impl Places {
    fn of(source: &str) -> Places {
        let starts: Vec<usize> = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        let line_of = |at: usize| starts.partition_point(|&start| start <= at);
        let table = |name: &str| source.lines().position(|line| line.trim() == name).map(|i| i + 1);
        let mut places = Places {
            theme: table("[theme]"),
            palette_table: table("[palette]"),
            ..Places::default()
        };
        let Ok(spanned) = toml::from_str::<Spanned>(source) else {
            return places;
        };
        let lines = |entries: BTreeMap<String, toml::Spanned<toml::Value>>| {
            entries
                .into_iter()
                .map(|(key, value)| (key, line_of(value.span().start)))
                .collect()
        };
        places.palette = lines(spanned.palette);
        places.derived = lines(spanned.derived);
        places.faces = lines(spanned.faces);
        places.syntax = Places::syntax_faces(source, line_of);
        if let Some(header) = spanned.theme {
            places.inherits = header.inherits.map(|i| line_of(i.span().start));
            places.kind = header.kind.map(|k| (line_of(k.span().start), k.into_inner()));
        }
        places
    }

    /// Match the theme reader's dotted capture names for both quoted keys and nested tables.
    /// Attribute tables also get entries, but no lookup uses them.
    fn syntax_faces(source: &str, line_of: impl Fn(usize) -> usize) -> FxHashMap<String, usize> {
        let mut lines = FxHashMap::default();
        let Ok(root) = toml::de::DeTable::parse(source) else {
            return lines;
        };
        let Some(toml::de::DeValue::Table(syntax)) = root.get_ref().get("syntax").map(|s| s.get_ref()) else {
            return lines;
        };
        let mut pending = vec![(String::new(), syntax)];
        while let Some((prefix, table)) = pending.pop() {
            for (key, value) in table {
                let toml::de::DeValue::Table(inner) = value.get_ref() else {
                    continue;
                };
                let name = if prefix.is_empty() {
                    key.get_ref().to_string()
                } else {
                    format!("{prefix}.{}", key.get_ref())
                };
                lines.insert(name.clone(), line_of(value.span().start));
                pending.push((name, inner));
            }
        }
        lines
    }

    fn face(&self, name: &str) -> Option<usize> {
        self.faces.get(name).or_else(|| self.syntax.get(name)).copied()
    }

    fn colour(&self, key: &str) -> Option<usize> {
        self.palette.get(key).or_else(|| self.derived.get(key)).copied()
    }
}

fn located(text: &str, file: &str) -> (Option<usize>, String) {
    let rest = text
        .strip_prefix(file)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(text);
    if let Some((line, what)) = rest.split_once(':')
        && let Ok(line) = line.trim().parse::<usize>()
    {
        ((line > 0).then_some(line), what.trim().to_owned())
    } else {
        (None, rest.trim().to_owned())
    }
}

pub fn check(ed: &Editor, source: &str, file: &str) -> Report {
    let mut report = Report::new(file);
    let mut def = match theme::parse(source, file) {
        Ok(def) => def,
        Err(err) => {
            let (line, what) = located(&err.0, file);
            report.add(line, Level::Error, what);
            return report;
        }
    };
    for warning in std::mem::take(&mut def.warnings) {
        let (line, what) = located(&warning, file);
        report.add(line, Level::Error, what);
    }
    check_def(ed, def, &Places::of(source), &mut report);
    report.findings.sort_by_key(|f| f.line.unwrap_or(0));
    report
}

pub fn check_defined(ed: &Editor, mut def: ThemeDef) -> Report {
    let mut report = Report::new(&format!("theme {}", def.name));
    for warning in std::mem::take(&mut def.warnings) {
        report.add(None, Level::Error, warning);
    }
    check_def(ed, def, &Places::default(), &mut report);
    report
}

fn check_def(ed: &Editor, def: ThemeDef, places: &Places, report: &mut Report) {
    report.theme = Some(Arc::clone(&def.name));
    if let Some((line, kind)) = &places.kind
        && !matches!(kind.as_str(), "dark" | "light")
    {
        report.add(
            Some(*line),
            Level::Error,
            format!("kind {kind:?}: a theme is \"dark\" or \"light\""),
        );
    }
    let parent = match def.inherits.as_deref() {
        Some(name) => match parent_of(ed, &def.name, name) {
            Ok(parent) => Some(parent),
            Err(why) => {
                report.add(places.inherits, Level::Error, why);
                unknown_faces(ed, &def, places, report);
                return;
            }
        },
        None => None,
    };
    let parent_keys: FxHashSet<Arc<str>> = parent.as_ref().map_or_else(FxHashSet::default, |p| {
        p.palette
            .keys()
            .cloned()
            .chain(p.derived.iter().map(|d| Arc::clone(&d.key)))
            .collect()
    });
    let merged = match parent {
        Some(parent) => parent.overlaid(def.clone()),
        None => def.clone(),
    };
    let palette = colours(&merged, &def, places, report);
    missing_roles(&palette, places, report);
    unknown_colours(&def, &palette, places, report);
    unknown_roles(&def, &parent_keys, places, report);
    unknown_faces(ed, &def, places, report);
    let faces: FxHashMap<&str, &FaceDesc> = merged.faces.iter().map(|(n, d)| (&**n, d)).collect();
    let own: FxHashSet<&str> = def.faces.iter().map(|(n, _)| &**n).collect();
    contrast(&faces, &palette, &own, places, report);
    highlights(&faces, &palette, &own, places, report);
    coloured_variables(&faces, &palette, &own, places, report);
}

/// Cache built-in keys and faces because the check runs on every theme file save.
struct Builtin {
    faces: FxHashSet<Arc<str>>,
    keys: FxHashSet<Arc<str>>,
}

impl Builtin {
    fn get() -> &'static Builtin {
        static BUILTIN: OnceLock<Builtin> = OnceLock::new();
        BUILTIN.get_or_init(|| {
            let mut builtin = Builtin {
                faces: FxHashSet::default(),
                keys: FxHashSet::default(),
            };
            for name in [theme::DEFAULT_THEME, "neutral"] {
                let Ok(def) = parse_builtin(name) else {
                    continue;
                };
                builtin.keys.extend(def.palette.into_keys());
                builtin.keys.extend(def.derived.into_iter().map(|d| d.key));
                builtin.faces.extend(def.faces.into_iter().map(|(face, _)| face));
            }
            builtin
        })
    }
}

pub fn known_face(ed: &Editor, name: &str) -> bool {
    if Builtin::get().faces.contains(name) {
        return true;
    }
    ed.reg.faces.id(name).is_some_and(|id| {
        ed.reg
            .faces
            .get(id)
            .is_some_and(|spec| *spec != FaceSpec::default())
            || ed.ext.get::<Faces>().is_some_and(|f| f.slots.contains_key(&id))
    })
}

/// As in theme binding, self-inheritance refers to the shadowed built-in theme.
fn parent_of(ed: &Editor, child: &str, name: &str) -> Result<ThemeDef, String> {
    let found = if name == child {
        find_builtin(ed, name, 1)
    } else {
        find_theme(ed, name, 1)
    };
    found.map_err(|err| format!("inherits {name:?}: {err}"))
}

fn colours(
    merged: &ThemeDef,
    own: &ThemeDef,
    places: &Places,
    report: &mut Report,
) -> FxHashMap<Arc<str>, Rgba> {
    let mut palette = merged.palette.clone();
    for derived in &merged.derived {
        let [a, b] = &derived.mix;
        if let (Some(x), Some(y)) = (palette.get(a).copied(), palette.get(b).copied()) {
            palette.insert(Arc::clone(&derived.key), theme::mix(x, y));
            continue;
        }
        if !own.derived.iter().any(|d| d.key == derived.key) {
            continue;
        }
        let line = places.derived.get(&*derived.key).copied();
        let lost: Vec<&str> = [a, b]
            .into_iter()
            .filter(|k| !palette.contains_key(*k))
            .map(|k| &**k)
            .collect();
        report.add(
            line,
            Level::Error,
            format!(
                "derived `{}` mixes {}, which no palette has",
                derived.key,
                quoted(&lost)
            ),
        );
    }
    palette
}

fn missing_roles(palette: &FxHashMap<Arc<str>, Rgba>, places: &Places, report: &mut Report) {
    let missing: Vec<&str> = roles().filter(|role| !palette.contains_key(*role)).collect();
    if missing.is_empty() {
        return;
    }
    report.add(
        places.palette_table.or(places.theme),
        Level::Warning,
        format!(
            "missing roles {} (`inherits = \"neutral\"` gives every role a default)",
            quoted(&missing)
        ),
    );
}

fn colour_keys(desc: &FaceDesc) -> impl Iterator<Item = &str> {
    let spec = &desc.spec;
    [
        spec.fg.as_ref(),
        spec.bg.as_ref(),
        spec.distant_fg.as_ref(),
        spec.overline.as_ref(),
        spec.strike.as_ref(),
        spec.underline.as_ref().and_then(|u| u.color.as_ref()),
        spec.boxed.as_ref().and_then(|b| b.color.as_ref()),
    ]
    .into_iter()
    .flatten()
    .filter_map(|colour| match colour {
        ColorRef::Palette(key) if &**key != FOREGROUND => Some(&**key),
        _ => None,
    })
}

fn unknown_colours(
    def: &ThemeDef,
    palette: &FxHashMap<Arc<str>, Rgba>,
    places: &Places,
    report: &mut Report,
) {
    for (name, desc) in &def.faces {
        let lost: Vec<&str> = colour_keys(desc).filter(|k| !palette.contains_key(*k)).collect();
        if lost.is_empty() {
            continue;
        }
        report.add(
            places.face(name),
            Level::Error,
            format!("face `{name}` names {}, which no palette has", quoted(&lost)),
        );
    }
}

fn unknown_roles(def: &ThemeDef, parent_keys: &FxHashSet<Arc<str>>, places: &Places, report: &mut Report) {
    let mut used: FxHashSet<&str> = def.faces.iter().flat_map(|(_, d)| colour_keys(d)).collect();
    used.extend(def.derived.iter().flat_map(|d| d.mix.iter().map(|k| &**k)));
    let mut unknown: Vec<(Option<usize>, &str)> = def
        .palette
        .keys()
        .chain(def.derived.iter().map(|d| &d.key))
        .filter(|key| {
            !(roles().any(|role| role == &***key)
                || parent_keys.contains(*key)
                || Builtin::get().keys.contains(*key)
                || used.contains(&***key))
        })
        .map(|key| (places.colour(key), &**key))
        .collect();
    unknown.sort_unstable();
    for (line, key) in unknown {
        report.add(
            line,
            Level::Warning,
            format!("`{key}` is no role, and nothing uses it"),
        );
    }
}

/// Dotted names may be captures.
fn unknown_faces(ed: &Editor, def: &ThemeDef, places: &Places, report: &mut Report) {
    let mut unknown: Vec<_> = def
        .faces
        .iter()
        .filter(|(name, _)| {
            !name.contains('.') && !places.syntax.contains_key(name.as_ref()) && !known_face(ed, name)
        })
        .map(|(name, _)| (places.face(name), name.as_ref()))
        .collect();
    unknown.sort_unstable();
    for (line, name) in unknown {
        report.add(line, Level::Warning, format!("ned has no face `{name}`"));
    }
}

fn inherited<'a>(faces: &FxHashMap<&'a str, &'a FaceDesc>, face: &'a str, fg: bool) -> Option<&'a ColorRef> {
    let mut seen = FxHashSet::default();
    let mut todo = vec![face];
    while let Some(name) = todo.pop() {
        if !seen.insert(name) {
            continue;
        }
        let Some(desc) = faces.get(name) else { continue };
        let colour = if fg { &desc.spec.fg } else { &desc.spec.bg };
        if colour.is_some() {
            return colour.as_ref();
        }
        todo.extend(desc.inherit.iter().rev().map(|s| s.as_ref()));
    }
    None
}

fn resolve(
    faces: &FxHashMap<&str, &FaceDesc>,
    palette: &FxHashMap<Arc<str>, Rgba>,
    face: &str,
    fg: bool,
) -> Option<(Arc<str>, Rgba)> {
    match inherited(faces, face, fg)? {
        ColorRef::Palette(key) => palette.get(key).map(|c| (Arc::clone(key), *c)),
        ColorRef::Rgba(c) => Some((Arc::from(c.to_string()), *c)),
    }
}

fn contrast(
    faces: &FxHashMap<&str, &FaceDesc>,
    palette: &FxHashMap<Arc<str>, Rgba>,
    own: &FxHashSet<&str>,
    places: &Places,
    report: &mut Report,
) {
    let pick = |face: &str, fg: bool| {
        resolve(faces, palette, face, fg).or_else(|| resolve(faces, palette, "default", fg))
    };
    let under = pick("default", false).map(|(_, bg)| opaque(bg));
    for face in TEXT_FACES.into_iter().filter(|face| faces.contains_key(face)) {
        let (Some((fg_key, fg)), Some((bg_key, bg))) = (pick(face, true), pick(face, false)) else {
            continue;
        };
        // A see-through background (a selection's, often) is drawn over the default one.
        let shown = over(bg, under.unwrap_or_else(|| opaque(bg)));
        let ratio = contrast_ratio(over(fg, shown), shown);
        if ratio >= MIN_CONTRAST {
            continue;
        }
        report.add(
            finding_line(face, &[&fg_key, &bg_key], own, places),
            Level::Warning,
            format!(
                "`{face}` contrasts {ratio:.1}:1 ({fg_key} {fg} on {bg_key} {bg}), under {MIN_CONTRAST}:1"
            ),
        );
    }
}

fn highlights(
    faces: &FxHashMap<&str, &FaceDesc>,
    palette: &FxHashMap<Arc<str>, Rgba>,
    own: &FxHashSet<&str>,
    places: &Places,
    report: &mut Report,
) {
    let base = resolve(faces, palette, "default", false).map(|(_, bg)| opaque(bg));
    // A highlight's background as drawn: laid over the background it lies on, itself over the text's.
    let shown = |face: &str, under: Option<Rgba>| {
        let (key, bg) = resolve(faces, palette, face, false)?;
        let under = under.or(base).unwrap_or_else(|| opaque(bg));
        Some((key, over(bg, under)))
    };
    // If only one face is local, point the warning at its definition.
    let line_of = |(face, key): (&str, &str), (other, other_key): (&str, &str)| {
        if own.contains(face) || !own.contains(other) {
            finding_line(face, &[key, other_key], own, places)
        } else {
            finding_line(other, &[other_key, key], own, places)
        }
    };
    let mut apart =
        |(face, key, a): (&str, &str, Rgba), (other, other_key, b): (&str, &str, Rgba), least: f64| {
            let distance = oklab_distance(a, b);
            if distance >= least {
                return;
            }
            report.add(
                line_of((face, key), (other, other_key)),
                Level::Warning,
                format!(
                    "`{face}` ({}) is {distance:.3} from `{other}` ({}), under {least}: hard to see",
                    colour_named(key, a),
                    colour_named(other_key, b)
                ),
            );
        };
    for (face, under, least) in HIGHLIGHTS {
        let Some((under_key, under_bg)) = shown(under, None) else {
            continue;
        };
        if let Some((key, bg)) = shown(face, Some(under_bg)) {
            apart((face, &key, bg), (under, &under_key, under_bg), least);
        }
    }
    let beside = HIGHLIGHTS_BESIDE
        .iter()
        .flat_map(|&(face, others)| others.iter().map(move |&other| (face, other)));
    let marks = MARK_SETS.iter().flat_map(|set| {
        set.iter()
            .enumerate()
            .flat_map(move |(i, &face)| set[i + 1..].iter().map(move |&other| (face, other)))
    });
    for (face, other) in beside.chain(marks) {
        if let (Some((key, bg)), Some((other_key, other_bg))) = (shown(face, None), shown(other, None)) {
            apart((face, &key, bg), (other, &other_key, other_bg), MIN_HIGHLIGHT);
        }
    }
    let unset: BTreeSet<&str> = HIGHLIGHTS
        .iter()
        .map(|(face, ..)| *face)
        .filter(|face| faces.contains_key(face) && !UNSET_HIGHLIGHTS.contains(face))
        .filter(|face| inherited(faces, face, false).is_none())
        .collect();
    for face in unset {
        report.add(
            finding_line(face, &[], own, places),
            Level::Warning,
            format!("`{face}` has no background: the highlight draws nothing"),
        );
    }
    let prompt = PROMPT_ROWS.iter().flat_map(|&(text, row, under)| {
        std::iter::once(text)
            .chain(MATCH_FACES)
            .map(move |text| (text, row, under))
    });
    let tinted = TINTED_LINES.iter().map(|&line| ("default", line, "default"));
    for (text, highlight, under) in prompt.chain(tinted) {
        let fg = resolve(faces, palette, text, true).or_else(|| resolve(faces, palette, "default", true));
        let bg = shown(under, None).and_then(|(_, under)| shown(highlight, Some(under)));
        let (Some((fg_key, fg)), Some((bg_key, bg))) = (fg, bg) else {
            continue;
        };
        let ratio = contrast_ratio(over(fg, bg), bg);
        if ratio >= MIN_READ_ON {
            continue;
        }
        let surface = if under == "default" {
            String::new()
        } else {
            format!(" over `{under}`")
        };
        report.add(
            line_of((text, &fg_key), (highlight, &bg_key)),
            Level::Warning,
            format!(
                "`{text}` on `{highlight}`{surface} contrasts {ratio:.1}:1 ({} on {}), under {MIN_READ_ON}:1: \
                 hard to read",
                colour_named(&fg_key, fg),
                colour_named(&bg_key, bg)
            ),
        );
    }
}

fn colour_named(key: &str, colour: Rgba) -> String {
    if key.starts_with('#') {
        colour.to_string()
    } else {
        format!("{key} {colour}")
    }
}

pub fn oklab_distance(a: Rgba, b: Rgba) -> f64 {
    let (a, b) = (oklab(a), oklab(b));
    a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f64>().sqrt()
}

fn finding_line(face: &str, keys: &[&str], own: &FxHashSet<&str>, places: &Places) -> Option<usize> {
    own.contains(face)
        .then(|| places.face(face))
        .flatten()
        .or_else(|| keys.iter().find_map(|key| places.colour(key)))
        .or(places.inherits)
}

fn coloured_variables(
    faces: &FxHashMap<&str, &FaceDesc>,
    palette: &FxHashMap<Arc<str>, Rgba>,
    own: &FxHashSet<&str>,
    places: &Places,
    report: &mut Report,
) {
    let Some((text_key, text)) = resolve(faces, palette, "default", true) else {
        return;
    };
    let coloured: Vec<(Option<usize>, Arc<str>, Rgba, &str)> = VARIABLE_FACES
        .into_iter()
        .filter_map(|face| {
            let (key, colour) = resolve(faces, palette, face, true).filter(|(_, c)| *c != text)?;
            Some((finding_line(face, &[&key], own, places), key, colour, face))
        })
        .collect();
    for same in coloured.chunk_by(|a, b| a.0 == b.0 && a.1 == b.1) {
        let (line, key, colour, _) = &same[0];
        let named: Vec<&str> = same.iter().map(|(.., face)| *face).collect();
        let verb = if named.len() == 1 { "colours" } else { "colour" };
        report.add(
            *line,
            Level::Warning,
            format!(
                "{} {verb} plain variables ({key} {colour}): ned's themes give them the text's colour \
                 ({text_key} {text})",
                quoted(&named)
            ),
        );
    }
}

fn opaque(c: Rgba) -> Rgba {
    Rgba::rgb(c.r, c.g, c.b)
}

fn over(colour: Rgba, under: Rgba) -> Rgba {
    let alpha = f64::from(colour.a) / 255.0;
    let blend = |c: u8, u: u8| {
        let mixed = (f64::from(c) * alpha + f64::from(u) * (1.0 - alpha)).round();
        mixed.clamp(0.0, 255.0) as u8
    };
    Rgba::rgb(
        blend(colour.r, under.r),
        blend(colour.g, under.g),
        blend(colour.b, under.b),
    )
}

fn quoted(keys: &[&str]) -> String {
    keys.iter()
        .map(|k| format!("`{k}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn user_dir(ed: &Editor) -> Option<PathBuf> {
    ed.ext.get::<Dirs>().map(|dirs| dirs.config().join("themes"))
}

enum Target {
    File(PathBuf),
    Named(Arc<str>),
}

fn visited_theme_file(ed: &Editor, inv: &Invocation) -> Option<PathBuf> {
    let b = ed.buffers.get(inv.buffer)?;
    let path = &b.file.as_ref()?.path;
    if path.extension().is_none_or(|x| x != "toml") {
        return None;
    }
    let text = b.text();
    let whole = text.slice(0..text.len()).to_cow();
    whole
        .lines()
        .any(|line| line.trim() == "[theme]")
        .then(|| path.clone())
}

async fn target(core: &AsyncCx, inv: &Invocation, args: &Args) -> Result<Target, CmdError> {
    match args.get(0) {
        Some(ArgValue::Text(text) | ArgValue::Value(Value::Str(text))) => return Ok(named(text)),
        Some(ArgValue::Path(path)) => return Ok(Target::File(path.clone())),
        _ => {}
    }
    let files = user_files(core).await;
    let (choices, default) = core.read(|r| {
        let ed = r.editor();
        let visited = visited_theme_file(ed, inv).map(|path| Arc::from(shown_file(ed, &path)));
        let default = visited
            .clone()
            .or_else(|| super::current_theme(ed))
            .unwrap_or_else(|| Arc::from(theme::DEFAULT_THEME));
        // The visited file comes first and is the default for an empty answer.
        let files = files.iter().map(|path| Arc::from(shown_file(ed, path)));
        let mut seen = FxHashSet::default();
        let choices: Vec<Choice> = visited
            .into_iter()
            .chain(super::theme_names(ed))
            .chain(files)
            .filter(|name: &Arc<str>| seen.insert(Arc::clone(name)))
            .map(|name| Choice::new(name, Vec::<Field>::new()))
            .collect();
        (choices, default)
    })?;
    let spec = ArgSpec::Choose {
        prompt: Arc::from(format!("Check theme (default {default}): ")),
        source: SourceSpec::Annotated(Arc::from(choices)),
    };
    let answer = match ask_with_default(core, Asker::of(inv), &spec, &default).await? {
        ArgValue::Text(text) if !text.is_empty() => text,
        _ => default,
    };
    Ok(named(&answer))
}

async fn user_files(core: &AsyncCx) -> Vec<PathBuf> {
    let Some(dir) = core.read(|r| user_dir(r.editor())).ok().flatten() else {
        return Vec::new();
    };
    let vfs = Arc::clone(&core.services().vfs);
    let Ok(entries) = vfs.list_dir(&dir).await else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .into_iter()
        .map(|entry| dir.join(&entry.name))
        .filter(|path| path.extension().is_some_and(|x| x == "toml"))
        .collect();
    files.sort();
    files
}

fn named(text: &str) -> Target {
    if text.ends_with(".toml") || text.contains('/') {
        Target::File(PathBuf::from(text))
    } else {
        Target::Named(Arc::from(text))
    }
}

/// Try the configuration directory first so paths shown in findings resolve from any buffer.
async fn resolved(core: &AsyncCx, inv: &Invocation, name: &Path) -> Result<PathBuf, CmdError> {
    let (config, dir) = core.read(|r| {
        let ed = r.editor();
        let config = ed.ext.get::<Dirs>().map(|dirs| dirs.config().join(name));
        let dir = ed
            .buffers
            .get(inv.buffer)
            .map(|b| b.dir.clone())
            .unwrap_or_default();
        (config, dir)
    })?;
    if name.is_relative()
        && !name.starts_with("~")
        && let Some(config) = config
    {
        let visited = core.read(|r| r.editor().buffers.visiting(&config).is_some())?;
        let vfs = Arc::clone(&core.services().vfs);
        if visited || vfs.stat(&config).await.is_ok() {
            return Ok(config);
        }
    }
    Ok(resolve_path(&dir, name))
}

/// The text of theme file `path`: its buffer's, unsaved edits included, else the file's.
async fn file_text(core: &AsyncCx, path: &Path) -> Result<String, CmdError> {
    let visited = core.read(|r| {
        let ed = r.editor();
        let b = ed.buffers.get(ed.buffers.visiting(path)?)?;
        Some(b.text().slice(0..b.text().len()).to_string())
    })?;
    if let Some(text) = visited {
        return Ok(text);
    }
    let vfs = Arc::clone(&core.services().vfs);
    let bytes = vfs
        .read(path)
        .await
        .map_err(|err| CmdError::user(format!("{}: {err}", ned_platform::path::shown(path))))?;
    String::from_utf8(bytes.to_vec())
        .map_err(|_| CmdError::user(format!("{}: not UTF-8", ned_platform::path::shown(path))))
}

/// Use `/` even on Windows for paths relative to the configuration directory.
pub fn shown_file(ed: &Editor, path: &Path) -> String {
    ed.ext
        .get::<Dirs>()
        .and_then(|dirs| path.strip_prefix(dirs.config()).ok())
        .map_or_else(
            || abbreviate(path),
            |relative| ned_platform::path::shown(relative).into_owned(),
        )
}

async fn report_on(core: &AsyncCx, inv: &Invocation, target: Target) -> Result<Report, CmdError> {
    let path = match target {
        Target::File(path) => resolved(core, inv, &path).await?,
        Target::Named(name) => {
            let defined = core.read(|r| super::defined_theme(r.editor(), &name))?;
            let Some(defined) = defined else {
                let source =
                    builtin_source(&name).ok_or_else(|| CmdError::user(format!("No theme named {name}")))?;
                return Ok(core.read(|r| check(r.editor(), source, &builtin_file(&name)))?);
            };
            match defined.file.as_deref() {
                Some(path) => resolved(core, inv, Path::new(path)).await?,
                None => return Ok(core.read(|r| check_defined(r.editor(), defined))?),
            }
        }
    };
    let text = file_text(core, &path).await?;
    Ok(core.read(|r| {
        let ed = r.editor();
        check(ed, &text, &shown_file(ed, &path))
    })?)
}

fn check_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let target = target(&core, &inv, &args).await?;
        let report = report_on(&core, &inv, target).await?;
        core.update(|cx| {
            let ed = cx.editor();
            for line in report.lines() {
                ed.messages.push(line);
            }
            ed.message(report.summary());
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        CHECK,
        "Check a theme: a theme file, the buffer visiting one, or a theme by name (the visited file or \
         the bound theme by default); `themes/mine.toml` is in the configuration directory. Names each \
         missing role, colour no palette has, unknown face or role, text that contrasts under 4.5:1, a \
         highlight too near its background or the highlight beside it, text or matches hard to read on a \
         highlight, and plain variables in another colour than the text's, with its line, in `Messages`.",
        Handler::Async(check_command),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_inheritance_is_deeper_than_theme_inheritance_and_can_cycle() {
        let mut src = String::from("[theme]\nname='test'\n[faces]\n");
        for i in 0..11 {
            src.push_str(&format!("f{i}={{inherit='f{}'}}\n", i + 1));
        }
        src.push_str("f11={bg='#aaaaaa',inherit='f0'}\n");
        let def = theme::parse(&src, "test").unwrap();
        let faces = def.faces.iter().map(|(n, d)| (n.as_ref(), d)).collect();
        assert!(inherited(&faces, "f0", false).is_some());
        assert!(inherited(&faces, "f0", true).is_none());
    }
}
