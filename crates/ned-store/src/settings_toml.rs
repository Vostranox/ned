// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Preserve hand edits and comments in `settings.toml`. A quoted `"group.name"`
//! and `name` in `[group]` can refer to the same option. Keep empty groups because their
//! headers own the preceding comments.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded};
use ned_platform::fs::{atomic, not_as_expected};
use serde_json::Value as Json;
use toml_edit::{Array, DocumentMut, InlineTable, Item, TableLike, Value};

use crate::StoreError;
use crate::atomic::{STATE_FILE_MODE, keep_aside};

const NEW_FILE: &str = "# ned settings — written by the settings menu (`settings.menu`, then S). Hand edits and comments are kept.\n";

pub const FORMAT_VERSION: i64 = 1;
pub const NIL_ERROR: &str = "settings.toml cannot hold nil, set it in init.lua";

/// Only the top-level `version` key is reserved. `[format]` holds formatter options.
pub const VERSION_KEY: &str = "version";

/// Decode a key while its value is still being typed. The rest of the file
/// need not parse yet. Most lines in a group have a single bare key.
pub fn option_key(key: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() || key.starts_with('#') {
        return None;
    }
    if key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Some(key.to_owned());
    }

    let parts = toml_edit::Key::parse(key).ok()?;
    Some(
        parts
            .iter()
            .map(toml_edit::Key::get)
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// The option group for help and completion. Arrays, faces and nested tables
/// such as `[agents.claude]` do not contain individual settings.
pub fn option_group(line: &str) -> Option<String> {
    let (key, tail) = line.trim_start().strip_prefix('[')?.split_once(']')?;
    let tail = tail.trim_start();
    if !tail.is_empty() && !tail.starts_with('#') {
        return None;
    }

    let name = option_key(key)?;
    (!name.is_empty() && name != "faces" && !name.contains('.')).then_some(name)
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("settings.toml:{line}:{column}: {message}")]
pub struct SettingsError {
    /// The line, from 1 (0: no place in the file).
    pub line: usize,
    /// The column, from 1.
    pub column: usize,
    pub message: String,
}

impl Kinded for SettingsError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    pub option: String,
    pub value: Json,
    /// One-based key line.
    pub line: usize,
    /// The column, from 1.
    pub column: usize,
}

pub type TableCheck = Arc<dyn Fn(&Json) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SettingEdit {
    pub option: String,
    /// None skips conflict checks. TOML has no null, so null denotes a missing key.
    pub previous: Option<Json>,
    /// Only change fields edited in the menu, even if Lua supplied the starting table.
    pub table: Option<Json>,
    pub check: Option<TableCheck>,
    pub value: Json,
    /// Remove a key back at its default unless it still holds hand edits.
    pub reset: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub option: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveReport {
    pub kept_broken: Option<PathBuf>,
    pub refused: Vec<Refused>,
    /// Final values and positions of accepted edits, including hand-merged fields. None means removed.
    pub written: BTreeMap<String, Option<Setting>>,
}

#[derive(Clone, Debug)]
pub struct SettingsFile {
    doc: DocumentMut,
    settings: Vec<Setting>,
    warnings: Vec<SettingsError>,
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsFile {
    pub fn new() -> Self {
        Self {
            doc: DocumentMut::from_str(&format!("{NEW_FILE}{VERSION_KEY} = {FORMAT_VERSION}\n"))
                .unwrap_or_default(),
            settings: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Parses `text`. Unsupported values stay in the document and give warnings in [`Self::into_settings`].
    pub fn parse(text: &str) -> Result<Self, SettingsError> {
        let lines = Lines::new(text);
        let parsed = toml_edit::Document::parse(text).map_err(|err| {
            let (line, column) = lines.place(err.span());
            SettingsError {
                line,
                column,
                message: err.message().to_owned(),
            }
        })?;
        let mut settings = Vec::new();
        let mut warnings = Vec::new();
        let mut add = |option: String, item: &Item, span| {
            let (line, column) = lines.place(span);
            match to_json(item) {
                Ok(value) => settings.push(Setting {
                    option,
                    value,
                    line,
                    column,
                }),
                Err(why) => warnings.push(SettingsError {
                    line,
                    column,
                    message: format!("{option}: {why}"),
                }),
            }
        };
        for (group, item) in parsed.as_table().iter() {
            match item.as_table_like() {
                Some(table) => {
                    for (name, value) in table.iter() {
                        let span = table.key(name).and_then(toml_edit::Key::span);
                        add(format!("{group}.{name}"), value, span);
                    }
                }
                None if group == VERSION_KEY => {}
                None => {
                    let span = parsed.as_table().key(group).and_then(toml_edit::Key::span);
                    add(group.to_owned(), item, span);
                }
            }
        }
        Ok(Self {
            doc: parsed.into_mut(),
            settings,
            warnings,
        })
    }

    pub fn settings(&self) -> &[Setting] {
        &self.settings
    }

    pub fn into_settings(self) -> (Vec<Setting>, Vec<SettingsError>) {
        (self.settings, self.warnings)
    }

    /// A conflict in one field rejects the whole option without blocking other edits.
    pub fn apply(&mut self, edits: &[SettingEdit]) -> Vec<Refused> {
        edits
            .iter()
            .filter_map(|edit| {
                let reason = self.apply_one(edit).err()?;
                Some(Refused {
                    option: edit.option.clone(),
                    reason,
                })
            })
            .collect()
    }

    fn apply_one(&mut self, edit: &SettingEdit) -> Result<(), String> {
        let option = edit.option.as_str();
        if option == VERSION_KEY {
            return Err(format!("`{VERSION_KEY}` is the version of the file"));
        }
        // Validate first to avoid leaving a new group or a partial table on failure.
        let before = edit.table.as_ref().or(edit.previous.as_ref());
        let merge_table = before.is_some_and(Json::is_object) && edit.value.is_object();
        if !edit.reset || merge_table {
            to_toml(&edit.value)?;
        }
        let root = self.doc.as_table_mut();
        let mut places = places(root, option);
        if let Some(previous) = &edit.previous {
            let current = places.last().and_then(|place| match &place.group {
                Some(group) => root
                    .get(group)
                    .and_then(Item::as_table_like)
                    .and_then(|t| t.get(&place.key)),
                None => root.get(&place.key),
            });
            let saved = (!previous.is_null()).then_some(previous);
            if merge_table && current.is_some() {
                check_field(option, before, Some(&edit.value), current, saved)?;
            } else {
                let new = (!edit.reset).then_some(&edit.value);
                check_field(option, saved, new, current, saved)?;
            }
        }
        if !edit.reset || (merge_table && !places.is_empty()) {
            let json = &edit.value;
            // A table under the whole name would read as a group.
            let fits = |place: &Place| place.group.is_some() || !json.is_object();
            // The last place counts at startup.
            let place = match places.iter().rposition(fits) {
                Some(at) => places.remove(at),
                None => Place::new(option),
            };
            if !fits(&place) {
                return Err("a table needs a group, as in `group.name`".to_owned());
            }
            let table: &mut dyn TableLike = match &place.group {
                Some(group) => group_table(root, group)?,
                None if root
                    .get(option)
                    .is_some_and(|item| item.as_table_like().is_some()) =>
                {
                    return Err(format!("`{option}` is a group of options"));
                }
                None => root,
            };
            let key = &place.key;
            // A merge can preserve fields the menu never saw if an unsupported value hid the setting.
            if merge_table
                && !self.warnings.is_empty()
                && let Some(item) = table.get(key)
            {
                to_json(item)?;
            }
            let original = edit.check.as_ref().and_then(|_| table.get(key).cloned());
            set_key(table, key, Some(json), before)?;
            if let (Some(check), Some(original), Some(merged)) = (&edit.check, original, table.get_mut(key))
                && let Err(reason) = to_json(merged).map_err(String::from).and_then(|v| check(&v))
            {
                *merged = original;
                return Err(reason);
            }
            // A reset may leave fields added by hand.
            if edit.reset
                && table
                    .get(key)
                    .is_some_and(|item| to_json(item).as_ref() == Ok(&edit.value))
            {
                table.remove(key);
            }
        }
        for place in places {
            let table: Option<&mut dyn TableLike> = match &place.group {
                Some(group) => root.get_mut(group).and_then(Item::as_table_like_mut),
                None => Some(&mut *root),
            };
            if let Some(table) = table {
                table.remove(&place.key);
            }
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        self.doc.to_string()
    }
}

pub const SCHEMA_LINE: &str = "#:schema ./settings.schema.json";

/// Take the locks in caller order. Hard links and directories that forbid temporary files
/// require an in-place write after backup. Preserve unparseable files before replacing them.
pub fn save(
    path: &Path,
    locks: &[impl AsRef<Path>],
    copies: Option<PathBuf>,
    edits: &[SettingEdit],
) -> Result<SaveReport, StoreError> {
    ned_platform::dirs::check_access(path).map_err(|err| StoreError::io(path, &err.into()))?;
    let target = atomic::resolve_target(path).map_err(|err| StoreError::io(path, &err))?;
    if let Some(dir) = target.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        ned_platform::fs::ops::create_dir_all(dir).map_err(|err| StoreError::io(dir, &err))?;
    }
    let _locks = crate::config::lock_settings(&target, locks)?;
    let snapshot = atomic::FileSnapshot::read(path).map_err(|err| StoreError::io(path, &err))?;
    save_locked(path, copies, edits, snapshot)
}

fn save_locked<'a>(
    path: &'a Path,
    copies: Option<PathBuf>,
    edits: &[SettingEdit],
    mut snapshot: atomic::FileSnapshot<'a>,
) -> Result<SaveReport, StoreError> {
    // A hand edit can bypass both locks. Stop if another writer keeps changing the file.
    let mut retried = false;
    loop {
        // Atomic replacement needs only directory access. Check the file on each attempt.
        if snapshot.bytes().is_some()
            && ned_platform::fs::if_present(ned_platform::fs::ops::writable(path))
                .map_err(|err| StoreError::io(path, &err))?
                == Some(false)
        {
            return Err(StoreError::io(path, &std::io::ErrorKind::PermissionDenied.into()));
        }
        let (report, text) = merge(path, snapshot.bytes(), edits)?;
        let Some(text) = text else {
            return Ok(report);
        };
        match snapshot.save(text.as_bytes(), copies.clone()) {
            Ok(_) => return Ok(report),
            Err(err) if !retried && not_as_expected(&err) => {
                retried = true;
                snapshot = atomic::FileSnapshot::read(path).map_err(|err| StoreError::io(path, &err))?;
            }
            Err(err) => return Err(StoreError::io(path, &err)),
        }
    }
}

fn merge(
    path: &Path,
    bytes: Option<&[u8]>,
    edits: &[SettingEdit],
) -> Result<(SaveReport, Option<String>), StoreError> {
    let mut report = SaveReport::default();
    let mut broken = None;
    let mut crlf = false;
    let mut bom = false;
    let mut file = if let Some(bytes) = bytes {
        let parsed = std::str::from_utf8(bytes)
            .map_err(|_| unplaced("the file is not UTF-8".to_owned()))
            .and_then(|text| {
                crlf = uses_crlf(text);
                bom = text.starts_with('\u{feff}');
                SettingsFile::parse(text)
            });
        match parsed {
            Ok(file) => file,
            Err(err) => {
                broken = Some((err, bytes));
                SettingsFile::new()
            }
        }
    } else {
        SettingsFile::new()
    };
    if let Err((kind, message)) = check_version(file.doc.as_table()) {
        return Err(StoreError::Io {
            path: path.to_owned(),
            kind,
            message,
        });
    }
    // An unparseable file is kept intact. Its replacement has no edits to compare against.
    report.refused = if broken.is_some() {
        let mut replacement = edits.to_vec();
        for edit in &mut replacement {
            edit.previous = None;
        }
        file.apply(&replacement)
    } else {
        file.apply(edits)
    };
    if !edits.is_empty() && report.refused.len() == edits.len() {
        return Ok((report, None));
    }
    if let Some((err, bytes)) = broken {
        let kept = keep_aside(path, "bad", |copy| {
            atomic::save_exclusive(copy, bytes, Some(STATE_FILE_MODE))
        })?;
        tracing::warn!(target: "ned_store", "{err}; the broken file is kept as {}", kept.display());
        report.kept_broken = Some(kept);
    }
    let mut text = file.render();
    drop(file);
    if crlf {
        text = text.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    if bom && !text.starts_with('\u{feff}') {
        text.insert(0, '\u{feff}');
    }
    let text = with_schema_line(&text).unwrap_or(text);
    // A table reset can leave fields added by hand. Use the same interpretation as startup.
    if !edits.is_empty()
        && let Ok(saved) = SettingsFile::parse(&text)
    {
        for edit in edits {
            if !report.refused.iter().any(|r| r.option == edit.option) {
                report.written.insert(edit.option.clone(), None);
            }
        }
        for setting in saved.settings {
            if let Some(entry) = report.written.get_mut(&setting.option) {
                *entry = Some(setting);
            }
        }
    }
    Ok((report, Some(text)))
}

/// Keep a user-supplied schema. Otherwise put a single schema line after any byte order mark.
fn with_schema_line(text: &str) -> Option<String> {
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", text),
    };
    let mut directives: Vec<_> = body
        .match_indices("#:schema")
        .filter(|(at, _)| *at == 0 || body.as_bytes()[at - 1] == b'\n')
        .map(|(at, _)| at..body[at..].find('\n').map_or(body.len(), |end| at + end + 1))
        .collect();
    if directives.iter().any(|line| line.start != 0) {
        // A line that looks like a schema comment can be literal text in a multiline string.
        use toml_edit::visit::Visit;
        struct Comments<'a>(&'a mut Vec<Range<usize>>);
        impl Visit<'_> for Comments<'_> {
            fn visit_string(&mut self, value: &toml_edit::Formatted<String>) {
                if let Some(span) = value.span() {
                    self.0.retain(|line| !span.contains(&line.start));
                }
            }
        }
        let document = toml_edit::Document::parse(body).ok()?;
        Comments(&mut directives).visit_table(document.as_table());
    }
    if matches!(directives.as_slice(), [line] if line.start == 0)
        || directives
            .iter()
            .any(|line| body[line.clone()].trim_end_matches(['\r', '\n']) != SCHEMA_LINE)
    {
        return None;
    }
    let newline = if uses_crlf(body) { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(text.len() + SCHEMA_LINE.len() + 2);
    out.push_str(bom);
    out.push_str(SCHEMA_LINE);
    out.push_str(newline);
    let mut previous = 0;
    for range in directives {
        out.push_str(&body[previous..range.start]);
        previous = range.end;
    }
    out.push_str(&body[previous..]);
    Some(out)
}

fn uses_crlf(text: &str) -> bool {
    text.split_inclusive('\n')
        .next()
        .is_some_and(|line| line.ends_with("\r\n"))
}

fn check_version(root: &toml_edit::Table) -> Result<(), (ErrorKind, String)> {
    let Some(version) = root.get(VERSION_KEY) else {
        return Ok(());
    };
    match version.as_integer() {
        Some(newer) if newer > FORMAT_VERSION => Err((
            ErrorKind::ReadOnly,
            format!("settings version {newer} is newer than this ned understands"),
        )),
        None if version.as_table_like().is_none() => Err((
            ErrorKind::InvalidArgument,
            format!("`{VERSION_KEY}` is the file's version, a number"),
        )),
        _ => Ok(()),
    }
}

struct Place {
    group: Option<String>,
    key: String,
}

impl Place {
    fn new(option: &str) -> Self {
        match option.split_once('.') {
            Some((group, key)) => Self {
                group: Some(group.to_owned()),
                key: key.to_owned(),
            },
            None => Self {
                group: None,
                key: option.to_owned(),
            },
        }
    }
}

/// The places that read as `option`, in the order [`SettingsFile::parse`] reads them.
fn places(root: &toml_edit::Table, option: &str) -> Vec<Place> {
    root.iter()
        .filter_map(|(name, item)| {
            let (group, key) = match item.as_table_like() {
                Some(table) => {
                    let key = option.strip_prefix(name)?.strip_prefix('.')?;
                    (Some(name.to_owned()), table.contains_key(key).then_some(key)?)
                }
                None => (None, (name == option).then_some(name)?),
            };
            Some(Place {
                group,
                key: key.to_owned(),
            })
        })
        .collect()
}

fn group_table<'a>(root: &'a mut toml_edit::Table, group: &str) -> Result<&'a mut dyn TableLike, String> {
    if !root.contains_key(group) {
        root.insert(group, toml_edit::table());
    }
    root.get_mut(group)
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| format!("`{group}` is a value, not a table"))
}

/// The menu determines which fields changed. Compare those with the saved file
/// even if the menu started with a different value supplied by Lua.
fn check_field(
    key: &str,
    before: Option<&Json>,
    after: Option<&Json>,
    current: Option<&Item>,
    saved: Option<&Json>,
) -> Result<(), String> {
    if let Some(table) = current.and_then(Item::as_table_like)
        && (before.is_some() || after.is_some())
        && before.is_none_or(Json::is_object)
        && after.is_none_or(Json::is_object)
        && saved.is_none_or(Json::is_object)
    {
        let empty = serde_json::Map::new();
        let old = before.and_then(Json::as_object).unwrap_or(&empty);
        let new = after.and_then(Json::as_object).unwrap_or(&empty);
        for name in old
            .keys()
            .chain(new.keys().filter(|name| !old.contains_key(*name)))
        {
            let (before, after) = (old.get(name), new.get(name));
            if before != after {
                let saved = saved.and_then(|v| v.get(name));
                check_field(name, before, after, table.get(name), saved)?;
            }
        }
        return Ok(());
    }
    let matches = current.map(to_json).transpose().is_ok_and(|disk| {
        same_field(disk.as_ref(), saved)
            || same_field(disk.as_ref(), after)
            || (saved.is_none() && same_field(disk.as_ref(), before))
    });
    if !matches {
        return Err(format!("`{key}` changed on disk"));
    }
    Ok(())
}

/// The option type can turn a TOML integer into a float or an integral float into an integer.
/// Compare both ways so rounding a large integer cannot hide a hand edit.
fn same_field(disk: Option<&Json>, menu: Option<&Json>) -> bool {
    match (disk, menu) {
        (Some(Json::Number(a)), Some(Json::Number(b))) if a.is_f64() != b.is_f64() => {
            let (int, float) = if a.is_f64() { (b, a) } else { (a, b) };
            int.as_i64()
                .zip(float.as_f64())
                .is_some_and(|(i, f)| i as f64 == f && i128::from(i) == f as i128)
        }
        (Some(Json::Array(a)), Some(Json::Array(b))) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_field(Some(a), Some(b)))
        }
        (Some(Json::Object(a)), Some(Json::Object(b))) => {
            a.len() == b.len() && a.iter().all(|(key, value)| same_field(Some(value), b.get(key)))
        }
        _ => disk == menu,
    }
}

/// Edit tables in place to preserve their form. Copy value decor to keep trailing comments.
fn set_key(
    table: &mut dyn TableLike,
    key: &str,
    json: Option<&Json>,
    previous: Option<&Json>,
) -> Result<(), String> {
    let before = previous.and_then(Json::as_object);
    let Some(json) = json else {
        if let (Some(fields), Some(old)) = (before, table.get_mut(key).and_then(Item::as_table_like_mut)) {
            for (name, value) in fields {
                set_key(old, name, None, Some(value))?;
            }
            if !old.is_empty() {
                return Ok(());
            }
        }
        table.remove(key);
        return Ok(());
    };
    if let (Json::Object(fields), Some(old)) = (json, table.get_mut(key).and_then(Item::as_table_like_mut)) {
        let gone: Vec<String> = old
            .iter()
            .filter(|(name, _)| {
                !fields.contains_key(*name) && previous.is_none_or(|map| map.get(*name).is_some())
            })
            .map(|(name, _)| name.to_owned())
            .collect();
        for name in gone {
            set_key(old, &name, None, before.and_then(|map| map.get(&name)))?;
        }
        for (name, value) in fields {
            // A field added on both sides can itself be a table. JSON indexes a missing field
            // as null, so the nested edit has a baseline with no fields to remove.
            let was = previous.map(|map| &map[name.as_str()]);
            if was != Some(value) {
                set_key(old, name, Some(value), was)?;
            }
        }
        // An empty dotted table has no key left to carry it into the file.
        if old.is_empty() && old.is_dotted() {
            table.insert(key, toml_edit::value(InlineTable::new()));
        }
        return Ok(());
    }
    if let (Json::Array(items), Some(array)) = (json, table.get_mut(key).and_then(Item::as_array_mut)) {
        return set_array(array, items);
    }
    let mut value = to_toml(json)?;
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *value.decor_mut() = old.decor().clone();
        *old = value;
    } else {
        table.insert(key, Item::Value(value));
    }
    Ok(())
}

/// Keep the spelling of unchanged values, including those shifted by an insertion or deletion.
/// `Array::replace` keeps the old value's comments and spacing.
fn set_array(array: &mut Array, items: &[Json]) -> Result<(), String> {
    let same = |old: &Value, new: &Json| value_json(old).is_ok_and(|v| same_field(Some(&v), Some(new)));
    let tail = (0..array.len())
        .rev()
        .zip(items.iter().rev())
        .take_while(|(i, item)| array.get(*i).is_some_and(|old| same(old, item)))
        .count();
    let old_end = array.len() - tail;
    let new_end = items.len() - tail;
    let shared = old_end.min(new_end);
    for (i, item) in items[..shared].iter().enumerate() {
        if let (Some(Value::Array(inner)), Json::Array(values)) = (array.get_mut(i), item) {
            set_array(inner, values)?;
        } else if !array.get(i).is_some_and(|old| same(old, item)) {
            array.replace(i, to_toml(item)?);
        }
    }
    if old_end != new_end {
        resize_array(array, shared..old_end, &items[shared..new_end])?;
    }
    Ok(())
}

/// After a comma, the next value's prefix (or the array's trailing text) starts with any
/// comment on the preceding value's line. The rest belongs to the next value or bracket.
fn array_gap(array: &Array, at: usize) -> (&str, &str) {
    let text = match array.get(at) {
        Some(value) => value.decor().prefix().and_then(|s| s.as_str()),
        None => array.trailing().as_str(),
    }
    .unwrap_or_default();
    text.split_at(text.find('\n').unwrap_or(0))
}

fn resize_array(array: &mut Array, gone: Range<usize>, added: &[Json]) -> Result<(), String> {
    // Without a final comma, the last item owns the space before the closing bracket.
    if gone.end == array.len()
        && !array.trailing_comma()
        && array.trailing().as_str() == Some("")
        && let Some(last) = array.get_mut(gone.end.saturating_sub(1))
    {
        let closing = last.decor().suffix().cloned().unwrap_or_default();
        last.decor_mut().set_suffix("");
        array.set_trailing(closing);
    }
    let at = gone.start;
    let mut comment = array_gap(array, at).0.to_owned();
    let rest = array_gap(array, gone.end).1.to_owned();
    let neighbour = at.min(array.len().saturating_sub(1));
    let indent = array_gap(array, neighbour)
        .1
        .rsplit_once('\n')
        .map(|(_, spaces)| format!("\n{spaces}"));
    for i in gone.rev() {
        array.remove(i);
    }
    for (i, item) in added.iter().enumerate() {
        let mut value = to_toml(item)?;
        if indent.is_some() || !comment.is_empty() {
            comment.push_str(indent.as_deref().unwrap_or("\n"));
            value.decor_mut().set_prefix(std::mem::take(&mut comment));
        }
        array.insert(at + i, value);
    }
    if !comment.is_empty() && !rest.starts_with('\n') {
        comment.push('\n');
    }
    comment.push_str(&rest);
    if let Some(next) = array.get_mut(at + added.len()) {
        next.decor_mut().set_prefix(comment);
    } else {
        array.set_trailing(comment);
    }
    Ok(())
}

fn to_toml(json: &Json) -> Result<Value, String> {
    Ok(match json {
        Json::Null => return Err(NIL_ERROR.to_owned()),
        Json::Bool(b) => Value::from(*b),
        Json::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::from(i),
            (None, Some(f)) if n.is_f64() => Value::from(f),
            _ => return Err(format!("{n} is too large for TOML")),
        },
        Json::String(s) => Value::from(s.as_str()),
        Json::Array(items) => {
            let mut array = Array::new();
            for item in items {
                array.push(to_toml(item)?);
            }
            array.fmt();
            Value::Array(array)
        }
        Json::Object(fields) => {
            let mut table = InlineTable::new();
            for (key, value) in fields {
                table.insert(key, to_toml(value)?);
            }
            table.fmt();
            Value::InlineTable(table)
        }
    })
}

/// Reject a whole setting if any part of it would change type on the way to JSON.
fn to_json(item: &Item) -> Result<Json, &'static str> {
    match item {
        Item::None => Err("missing value"),
        Item::Value(value) => value_json(value),
        Item::Table(table) => table_json(table),
        Item::ArrayOfTables(tables) => tables
            .iter()
            .map(|table| table_json(table))
            .collect::<Result<_, _>>()
            .map(Json::Array),
    }
}

fn table_json(table: &dyn TableLike) -> Result<Json, &'static str> {
    table
        .iter()
        .map(|(k, v)| Ok((k.to_owned(), to_json(v)?)))
        .collect::<Result<_, _>>()
        .map(Json::Object)
}

fn value_json(value: &Value) -> Result<Json, &'static str> {
    Ok(match value {
        Value::String(s) => Json::from(s.value().as_str()),
        Value::Integer(i) => Json::from(*i.value()),
        Value::Float(f) => {
            Json::Number(serde_json::Number::from_f64(*f.value()).ok_or("expected a finite number")?)
        }
        Value::Boolean(b) => Json::from(*b.value()),
        Value::Datetime(_) => return Err("quote dates and times to use them as text"),
        Value::Array(array) => Json::Array(array.iter().map(value_json).collect::<Result<_, _>>()?),
        Value::InlineTable(table) => table_json(table)?,
    })
}

/// Key spans can arrive out of order when a file uses dotted keys. Index long lines too, so
/// finding every column in an inline table never counts the same long prefix over and over.
struct Lines<'a> {
    text: &'a str,
    /// Byte offset, line and character column at each line start and every 256 characters.
    points: Vec<(usize, usize, usize)>,
}

impl<'a> Lines<'a> {
    const STEP: usize = 256;

    fn new(text: &'a str) -> Self {
        let mut points = Vec::new();
        let mut start = 0;
        for (line, content) in text.split('\n').enumerate() {
            points.push((start, line + 1, 1));
            if content.len() > Self::STEP {
                for (col, (byte, _)) in content.char_indices().enumerate().step_by(Self::STEP).skip(1) {
                    points.push((start + byte, line + 1, col + 1));
                }
            }
            start += content.len() + 1;
        }
        Self { text, points }
    }

    /// Line and character column from 1, or (0, 0) for an item without a span.
    fn place(&self, span: Option<Range<usize>>) -> (usize, usize) {
        let Some(span) = span else { return (0, 0) };
        let start = span.start.min(self.text.len());
        let next = self.points.partition_point(|&(at, ..)| at <= start);
        let (at, line, column) = self.points[next - 1];
        let before = self.text.get(at..start).unwrap_or_default();
        (line, column + before.chars().count())
    }
}

fn unplaced(message: String) -> SettingsError {
    SettingsError {
        line: 0,
        column: 0,
        message,
    }
}

#[cfg(test)]
mod tests {
    use crate::atomic::suffixed;
    use crate::unix_seconds;
    use serde_json::json;
    use std::fs;
    use std::time::SystemTime;

    use super::*;

    const HAND_WRITTEN: &str = r#"# ned settings - written by the settings menu (C-x .); comments are preserved.
version = 1

[completion]
style = "none"      # none | minimal | full
ui = "popup"
keys = "tab-and-enter"

# The look.
[ui]
font = { family = "JetBrainsMono Nerd Font Mono", size = 10.5 }
opacity = 100

[lsp]
enable = false
"#;

    fn edit(option: &str, value: Option<Json>) -> SettingEdit {
        SettingEdit {
            option: option.to_owned(),
            reset: value.is_none(),
            value: value.unwrap_or_default(),
            ..Default::default()
        }
    }

    #[test]
    fn a_long_inline_table_has_indexed_character_columns() {
        let text = format!(
            "a.x = 1\nb = {{ first = '{}', last = 2 }}\na.y = 3\n",
            "猫".repeat(4096)
        );
        let lines = Lines::new(&text);
        let last = text.find("last").unwrap();
        let at = lines.points.iter().rfind(|p| p.0 <= last).unwrap().0;
        assert!(text[at..last].chars().count() < Lines::STEP);
        let file = SettingsFile::parse(&text).unwrap();
        let last = file.settings().iter().find(|s| s.option == "b.last").unwrap();
        assert_eq!((last.line, last.column), (2, 4096 + 19));
    }

    #[test]
    fn unsupported_literals_warn_at_the_setting_and_survive_a_save() {
        let text = "[frame]\n  title = 2026-12-24 # keep\nopacity = 80\n[prompt]\n\
                    command_layouts = { 'buffer.switch' = { layout = 'float', scale = inf } }\n";
        let mut file = SettingsFile::parse(text).unwrap();
        assert_eq!(file.settings().len(), 1);
        assert_eq!(file.settings()[0].option, "frame.opacity");
        let warnings = &file.warnings;
        assert_eq!(warnings.len(), 2);
        assert_eq!((warnings[0].line, warnings[0].column), (2, 3));
        assert!(warnings[0].message.contains("frame.title"));
        assert_eq!((warnings[1].line, warnings[1].column), (5, 1));
        assert!(warnings[1].message.contains("prompt.command_layouts"));
        assert!(file.apply(&[edit("frame.opacity", Some(json!(90)))]).is_empty());
        assert_eq!(file.render(), text.replace("80", "90"));
    }

    #[test]
    fn saving_changes_only_the_saved_keys_and_keeps_comments_and_tables() {
        let mut file = SettingsFile::parse(HAND_WRITTEN).unwrap();
        let refused = file.apply(&[
            edit("completion.style", Some(json!("minimal"))),
            edit("completion.keys", Some(json!("tab-only"))),
            edit("ui.list_max_height", Some(json!(20))),
            edit("picker.enable", Some(json!(true))),
            edit("lsp.enable", None),
            edit("missing.key", None),
            edit("theme", Some(json!("gruber"))),
        ]);
        assert_eq!(refused, []);
        let text = file.render();
        assert!(
            text.contains("style = \"minimal\"      # none | minimal | full\n"),
            "{text}"
        );
        assert!(text.contains("keys = \"tab-only\"\n"), "{text}");
        assert!(text.contains("# The look.\n[ui]\n"), "{text}");
        assert!(text.contains("[picker]\nenable = true\n"), "{text}");
        assert!(text.contains("[lsp]\n"), "an emptied table stays: {text}");
        assert!(!text.contains("enable = false"), "{text}");
        assert!(!text.contains("[missing]"), "{text}");
        let again = SettingsFile::parse(&text).unwrap();
        let theme = again.settings().iter().find(|s| s.option == "theme").unwrap();
        assert_eq!(theme.value, json!("gruber"));

        assert_eq!(
            file.apply(&[edit("theme.x", Some(json!(1)))]).len(),
            1,
            "theme is a value"
        );
    }

    #[test]
    fn adding_and_removing_a_neighbour_keeps_the_comment_after_a_comma() {
        for comma in ["", ","] {
            let before = format!("[user]\nitems = [\n  'a', # first\n  'b'{comma} # second\n]\n");
            for (items, after) in [
                (json!(["a", "x", "b"]), before.replace("  'b'", "  \"x\",\n  'b'")),
                (
                    json!(["a", "b", "x"]),
                    before.replace(
                        &format!("{comma} # second"),
                        &format!(", # second\n  \"x\"{comma}"),
                    ),
                ),
            ] {
                let mut file = SettingsFile::parse(&before).unwrap();
                assert_eq!(file.apply(&[edit("user.items", Some(items))]), []);
                assert_eq!(file.render(), after);
                let mut file = SettingsFile::parse(&after).unwrap();
                assert_eq!(file.apply(&[edit("user.items", Some(json!(["a", "b"])))]), []);
                assert_eq!(file.render(), before);
            }
        }
    }

    #[test]
    fn a_table_edit_only_changes_the_fields_edited_in_the_menu() {
        let mut file = SettingsFile::parse(
            "[ui.font]\n# Keep this\nsize = 11 # points\nweight = 300\nfamily = 'new' # local\n\
             extra = { a = 1, b = 9 }\nadded = { hand = 7 }\n",
        )
        .unwrap();
        let change = SettingEdit {
            option: "ui.font".to_owned(),
            previous: Some(
                json!({"size": 11, "weight": 300, "family": "old", "gone": true, "extra": {"a": 1}}),
            ),
            value: json!({"size": 14, "family": "old", "gone": true, "extra": {"a": 2}, "added": {"menu": 3}}),
            reset: false,
            ..Default::default()
        };
        assert!(file.apply(&[change]).is_empty());
        let text = file.render();
        assert!(
            text.contains("# Keep this\nsize = 14 # points\nfamily = 'new' # local\n"),
            "{text}"
        );
        assert!(text.contains("extra = { a = 2, b = 9 }"), "{text}");
        assert!(text.contains("hand = 7") && text.contains("menu = 3"), "{text}");
        assert!(!text.contains("weight") && !text.contains("gone"), "{text}");
        let reset = SettingEdit {
            option: "ui.font".to_owned(),
            previous: Some(json!({"size": 14, "extra": {"a": 2}, "family": "old", "added": {"menu": 3}})),
            value: json!({"family": "old"}),
            reset: true,
            ..Default::default()
        };
        let mut clean = SettingsFile::parse("[ui.font]\nsize = 14\nfamily = 'old'\n").unwrap();
        assert!(clean.apply(std::slice::from_ref(&reset)).is_empty());
        assert!(!clean.render().contains("font"));
        assert!(file.apply(&[reset]).is_empty());
        let text = file.render();
        assert!(
            !text.contains("size")
                && text.contains("b = 9")
                && text.contains("# local")
                && text.contains("hand = 7"),
            "{text}"
        );
    }

    #[test]
    fn a_conflict_leaves_the_whole_table_untouched() {
        for (before, after, disk) in [
            (json!({}), json!({"new": "yes"}), "build_date = 2026-12-24"),
            (json!({"a": 1}), json!({}), "a = 1, extra = { scale = inf }"),
            (json!({"a": 1, "b": 2}), json!({"a": 3, "b": 4}), "a = 1, b = 5"),
            (json!({"b": 2}), json!({"b": 4}), "a = 1"),
            (json!({}), json!({"b": 4}), "b = 5"),
            (json!({"b": 2}), json!({}), "b = 5"),
            (json!({"b": {"c": 1}}), json!({}), "b = { c = 2 }"),
            (
                json!({"b": 9007199254740992.0}),
                json!({"b": 4}),
                "b = 9007199254740993",
            ),
        ] {
            let text = format!("[user]\nmap = {{ {disk} }} # mine\n");
            let mut file = SettingsFile::parse(&text).unwrap();
            let refused = file.apply(&[SettingEdit {
                option: "user.map".to_owned(),
                previous: Some(before),
                reset: after == json!({}),
                value: after,
                ..Default::default()
            }]);
            assert_eq!(refused.len(), 1, "{text}");
            assert_eq!(refused[0].option, "user.map");
            assert_eq!(file.render(), text);
        }
    }

    #[test]
    fn deletion_only_conflicts_if_the_menu_would_recreate_the_key() {
        let mut change = edit("frame.opacity", Some(json!(73)));
        change.previous = Some(json!(70));
        let mut file = SettingsFile::new();
        assert_eq!(file.apply(std::slice::from_ref(&change)).len(), 1);
        change.reset = true;
        assert!(file.apply(std::slice::from_ref(&change)).is_empty());
        assert!(!file.render().contains("opacity"));

        let mut file = SettingsFile::parse("[frame]\nopacity = 70\n").unwrap();
        change.previous = Some(Json::Null);
        assert_eq!(file.apply(&[change]).len(), 1);
        assert!(file.render().contains("opacity = 70"));
    }

    #[test]
    fn clearing_the_last_dotted_field_preserves_an_explicit_empty_map() {
        let mut file = SettingsFile::parse("[keys]\nfallbacks.\"C-j\" = \"RET\"\n").unwrap();
        let mut change = edit("keys.fallbacks", Some(json!({})));
        change.previous = Some(json!({"C-j": "RET"}));
        assert!(file.apply(&[change]).is_empty());
        let saved = SettingsFile::parse(&file.render()).unwrap();
        assert_eq!(saved.settings()[0].option, "keys.fallbacks");
        assert_eq!(saved.settings()[0].value, json!({}));
    }

    #[test]
    fn a_retry_must_not_replace_a_read_only_file() {
        let dir = ned_platform::test_tools::Scratch::new("settings-readonly").unwrap();
        let path = dir.join("settings.toml");
        let missing = atomic::FileSnapshot::read(&path).unwrap();
        fs::write(&path, "# protected\n").unwrap();
        let original = fs::metadata(&path).unwrap().permissions();
        let mut protected = original.clone();
        protected.set_readonly(true);
        fs::set_permissions(&path, protected).unwrap();
        let writable = ned_platform::fs::ops::writable(&path).unwrap();
        let result = save_locked(&path, None, &[edit("font.size", Some(json!(12)))], missing);
        fs::set_permissions(&path, original).unwrap();
        if !writable {
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(path).unwrap(), "# protected\n");
        }
    }

    #[test]
    fn a_retry_checks_table_fields_again_and_saves_other_options() {
        let dir = ned_platform::test_tools::Scratch::new("settings-fields").unwrap();
        let path = dir.join("settings.toml");
        let original = "[prompt.command_layouts]\n\"buffer.switch\" = \"list\" # mine\n";
        fs::write(&path, original).unwrap();
        let snapshot = atomic::FileSnapshot::read(&path).unwrap();
        let layouts = SettingEdit {
            option: "prompt.command_layouts".to_owned(),
            previous: Some(json!({"buffer.switch": "list"})),
            value: json!({"buffer.switch": "float"}),
            reset: false,
            ..Default::default()
        };
        let hand = original.replace("list", "inline");
        fs::write(&path, &hand).unwrap();
        let edits = [layouts.clone(), edit("ui.opacity", Some(json!(80)))];
        let report = save_locked(&path, None, &edits, snapshot).unwrap();
        assert_eq!(report.refused.len(), 1);
        assert!(report.refused[0].reason.contains("buffer.switch"));
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains(&hand) && saved.contains("opacity = 80"), "{saved}");

        // Identical edits by both writers are safe to merge.
        let mut file = SettingsFile::parse(&original.replace("list", "float")).unwrap();
        assert!(file.apply(&[layouts]).is_empty());
        assert!(file.render().contains("\"float\" # mine"));
    }

    #[test]
    fn a_save_merges_again_after_creation_or_a_rewrite_in_the_same_clock_tick() {
        use ned_platform::test_tools::{Scratch, set_modified};
        let dir = Scratch::new("settings-rewrite").unwrap();
        let path = dir.join("settings.toml");
        let changes = [edit("font.size", Some(json!(12)))];
        let missing = atomic::FileSnapshot::read(&path).unwrap();
        fs::write(&path, "# one\n").unwrap();
        save_locked(&path, None, &changes, missing).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.contains("# one") && first.contains("size = 12"), "{first}");

        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        let original = atomic::FileSnapshot::read(&path).unwrap();
        fs::write(&path, first.replace("# one", "# two")).unwrap();
        set_modified(&path, stamp).unwrap();
        save_locked(&path, None, &[edit("font.size", Some(json!(13)))], original).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("# two") && saved.contains("size = 13"), "{saved}");
    }

    #[test]
    fn state_and_runtime_can_share_one_settings_lock() {
        let dir = ned_platform::test_tools::Scratch::new("settings-lock").unwrap();
        let path = dir.join("settings.toml");
        let state = dir.join("state");
        let locks = [&state, &state, &state.join("../state")];
        save(&path, &locks, None, &[edit("theme", Some(json!("dusk")))]).unwrap();
        assert!(fs::read_to_string(path).unwrap().contains("dusk"));
    }

    #[test]
    fn writers_through_different_links_lock_the_same_settings_file() {
        let dir = std::env::temp_dir().join(format!("ned-settings-links-{}", std::process::id()));
        let state = dir.join("state");
        let dotfiles = dir.join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let file = dotfiles.join("settings.toml");
        let links = [dir.join("a"), dir.join("b")];
        for (link, target) in links
            .iter()
            .zip(["dotfiles/settings.toml", "dotfiles/../dotfiles/settings.toml"])
        {
            if !ned_platform::test_tools::symlink_or_skip(target, link) {
                fs::remove_dir_all(dir).unwrap();
                return;
            }
        }
        save(&links[0], &[&state], None, &[]).unwrap();
        assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1);
        let lock = fs::read_dir(&state).unwrap().next().unwrap().unwrap().path();
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        for path in [&links[0], &links[1], &file] {
            assert!(save(path, &[&state], None, &[edit("theme", Some(json!("x")))]).is_err());
        }
        save(&dir.join("other.toml"), &[&state], None, &[]).unwrap();
        fs::remove_dir(&lock).unwrap();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for (path, option) in links.iter().zip(["ui.opacity", "ui.list_max_height"]) {
                let (ready, state) = (&ready, &state);
                s.spawn(move || {
                    ready.wait();
                    save(path, &[state], None, &[edit(option, Some(json!(50)))]).unwrap();
                });
            }
        });
        let settings = SettingsFile::parse(&fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(settings.settings().len(), 2);
        assert!(links.iter().all(|link| link.is_symlink()));
        assert!(lock.is_file());
        assert_eq!(fs::read_dir(&dotfiles).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writable_settings_can_be_saved_in_a_read_only_directory() {
        let dir = std::env::temp_dir().join(format!("ned-settings-denied-{}", std::process::id()));
        let config = dir.join("config");
        fs::create_dir_all(&config).unwrap();
        let file = config.join("settings.toml");
        fs::write(&file, "version = 1\n").unwrap();
        if let Some(mode) = ned_platform::test_tools::mode(&config).unwrap() {
            ned_platform::test_tools::set_mode(&config, 0o500).unwrap();
            let result = save(
                &file,
                &[&dir.join("state")],
                Some(dir.join("state/save-copies")),
                &[edit("font.size", Some(json!(13)))],
            );
            ned_platform::test_tools::set_mode(&config, mode).unwrap();
            result.unwrap();
            assert!(fs::read_to_string(file).unwrap().contains("size = 13"));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_twice_through_a_link_keeps_every_broken_file() {
        let dir = std::env::temp_dir().join(format!("ned-settings-backups-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.toml");
        let target = dir.join("dotfile");
        fs::write(&target, "[broken").unwrap();
        if ned_platform::test_tools::symlink_or_skip("dotfile", &file) {
            let stamp = unix_seconds(SystemTime::now());
            for t in stamp..=stamp + 5 {
                let copy = suffixed(&file, &format!(".bad-{t}"));
                fs::write(copy, "older").unwrap();
            }
            let state = dir.join("state");
            let first = save(&file, &[&state], None, &[]).unwrap().kept_broken.unwrap();
            fs::write(&target, "[second").unwrap();
            let second = save(&file, &[&state], None, &[]).unwrap().kept_broken.unwrap();
            assert!(file.is_symlink());
            assert_ne!(first, second);
            assert_eq!(fs::read_to_string(first).unwrap(), "[broken");
            assert_eq!(fs::read_to_string(second).unwrap(), "[second");
            assert_eq!(
                fs::read_to_string(suffixed(&file, &format!(".bad-{stamp}"))).unwrap(),
                "older"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_with_an_unclear_version_stays_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("ned-settings-unclear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (file, state) = (dir.join("settings.toml"), dir.join("state"));
        for (header, kind) in [
            ("version = 2\nformat = 1\n", ErrorKind::ReadOnly),
            ("version = false\nformat = 2\n", ErrorKind::InvalidArgument),
            ("version = \"2\"\n", ErrorKind::InvalidArgument),
        ] {
            let text = format!("{header}[ui]\r\nopacity  = 100\n");
            fs::write(&file, &text).unwrap();
            for change in [
                edit("ui.opacity", Some(json!(75))),
                edit("ui.opacity", None),
                edit("format.with", Some(json!("server"))),
            ] {
                let err = save(&file, &[&state], None, &[change]).unwrap_err();
                assert_eq!(err.kind(), kind, "{header}");
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
        fs::write(&file, "version = 1\n[format]\nrustfmt_program = \"rf\"\n").unwrap();
        let report = save(
            &file,
            &[&state],
            None,
            &[edit("format.with", Some(json!("server")))],
        )
        .unwrap();
        assert_eq!(report.refused, []);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newer_settings_are_read_only_and_never_backed_up_as_broken() {
        let dir = std::env::temp_dir().join(format!("ned-settings-future-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.toml");
        for version in [FORMAT_VERSION + 1, i64::MAX] {
            let text = format!("{VERSION_KEY} = {version}\n[ui]\nopacity = 100\n");
            fs::write(&file, &text).unwrap();
            let err = save(
                &file,
                &[&dir.join("state")],
                Some(dir.join("state/save-copies")),
                &[edit("ui.opacity", Some(json!(75)))],
            )
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ReadOnly);
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .all(|e| !e.unwrap().path().to_string_lossy().contains(".bad-"))
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
