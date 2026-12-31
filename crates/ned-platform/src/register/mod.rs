// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Per-user Windows registration. Never write through `HKEY_CLASSES_ROOT`, which can
//! change machine-wide classes when elevated. Unregister removes only matching recorded
//! values and prunes only empty keys created by registration.

#[cfg(windows)]
mod windows;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::dirs::test_guard_armed;
use crate::open_with::EXTENSIONS;

/// Must match the ID used for toasts, taskbar grouping and the Start menu shortcut.
pub const APP_USER_MODEL_ID: &str = "ned.editor";

pub const PROG_ID: &str = "ned.file";

pub const GUI_EXE: &str = "ned-editor.exe";

pub const CLI_EXE: &str = "ned.exe";

fn shortcut_name() -> String {
    format!("{}.lnk", crate::PRODUCT_NAME)
}

const CLASSES: &str = r"Software\Classes";

const APP_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\App Paths\ned.exe";

const ENVIRONMENT: &str = "Environment";
const PATH_VALUE: &str = "Path";

const RECORD: &str = r"Software\ned\register";

/// Treat these roots as pre-existing, even in a scratch hive.
const ROOTS: [&str; 4] = [
    "Software",
    CLASSES,
    r"Software\Microsoft\Windows\CurrentVersion",
    ENVIRONMENT,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    User,
    /// Redirect `HKEY_CURRENT_USER` and the Start menu for tests.
    Scratch {
        key: String,
        start_menu: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    Text(String),
    Expand(String),
    /// `REG_NONE` with no bytes for `OpenWithProgids`.
    Empty,
}

/// An empty `name` selects the key's default value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    pub key: String,
    pub name: String,
    pub data: Data,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub gui: PathBuf,
    pub cli: PathBuf,
    pub dir: PathBuf,
    /// The registration keys, pruned only when created here and left empty.
    pub owned: Vec<String>,
    pub values: Vec<Value>,
}

impl Plan {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn describe(&self, start_menu: Option<&Path>) -> Vec<String> {
        let mut lines: Vec<String> = self.values.iter().map(Value::describe).collect();
        lines.push(format!(
            r"HKCU\{ENVIRONMENT} {PATH_VALUE} += {}",
            self.dir().display()
        ));
        let shortcut = start_menu.unwrap_or_else(|| Path::new("")).join(shortcut_name());
        lines.push(format!(
            "Start menu: {} -> {} (AppUserModelID {APP_USER_MODEL_ID})",
            crate::path::shown(&shortcut),
            crate::path::shown(&self.gui)
        ));
        lines
    }
}

/// Use Windows paths even in tests on other platforms.
fn installation(cli: &Path) -> (PathBuf, PathBuf) {
    let text = cli.to_string_lossy();
    let dir = plain(Path::new(text.rfind(['\\', '/']).map_or("", |at| &text[..at])));
    let dir_text = dir.to_string_lossy();
    let separator = if dir_text.ends_with('\\') { "" } else { "\\" };
    let gui = PathBuf::from(format!("{dir_text}{separator}{GUI_EXE}"));
    (dir, gui)
}

pub fn plan(cli: &Path) -> Plan {
    let cli = plain(cli);
    let (dir, gui) = installation(&cli);
    let open = |argument: &str| format!("\"{}\" \"{argument}\"", gui.display());
    let icon = format!("\"{}\",0", gui.display());
    let class = |key: &str| format!(r"{CLASSES}\{key}");
    let text = |key: String, name: &str, data: String| Value {
        key,
        name: name.to_owned(),
        data: Data::Text(data),
    };
    let progid = class(PROG_ID);
    let app = class(&format!(r"Applications\{GUI_EXE}"));
    let menus = [
        (class(r"*\shell\ned"), "%1"),
        (class(r"Directory\shell\ned"), "%V"),
        (class(r"Directory\Background\shell\ned"), "%V"),
    ];
    let aumid = class(&format!(r"AppUserModelId\{APP_USER_MODEL_ID}"));
    let mut values = vec![
        text(progid.clone(), "", format!("Text file ({})", crate::PRODUCT_NAME)),
        text(format!(r"{progid}\DefaultIcon"), "", icon.clone()),
        text(format!(r"{progid}\shell\open\command"), "", open("%1")),
        text(app.clone(), "FriendlyAppName", crate::PRODUCT_NAME.to_owned()),
        text(format!(r"{app}\DefaultIcon"), "", icon.clone()),
        text(format!(r"{app}\shell\open\command"), "", open("%1")),
    ];
    for ext in EXTENSIONS {
        values.push(Value {
            key: format!(r"{app}\SupportedTypes"),
            name: format!(".{ext}"),
            data: Data::Text(String::new()),
        });
    }
    for (key, argument) in &menus {
        values.push(text(
            key.clone(),
            "",
            format!("Open with {}", crate::PRODUCT_NAME),
        ));
        values.push(text(key.clone(), "Icon", icon.clone()));
        values.push(text(format!(r"{key}\command"), "", open(argument)));
    }
    values.push(text(APP_PATH.to_owned(), "", cli.display().to_string()));
    values.push(text(APP_PATH.to_owned(), "Path", dir.display().to_string()));
    values.push(text(aumid.clone(), "DisplayName", crate::PRODUCT_NAME.to_owned()));
    for ext in EXTENSIONS {
        values.push(Value {
            key: class(&format!(r".{ext}\OpenWithProgids")),
            name: PROG_ID.to_owned(),
            data: Data::Empty,
        });
    }
    let mut owned = vec![progid, app, APP_PATH.to_owned(), aumid, RECORD.to_owned()];
    owned.extend(menus.into_iter().map(|(key, _)| key));
    Plan {
        gui,
        cli,
        dir,
        owned,
        values,
    }
}

/// Explorer command lines reject verbatim drive paths.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let text = match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with(r"UNC\") => rest,
        _ => &text,
    };
    let trimmed = text.trim_end_matches(['\\', '/']);
    // A drive's root keeps its separator.
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        return PathBuf::from(format!(r"{trimmed}\"));
    }
    PathBuf::from(trimmed)
}

fn is_below(key: &str, ancestor: &str) -> bool {
    key.eq_ignore_ascii_case(ancestor)
        || key.len() > ancestor.len()
            && key.as_bytes()[ancestor.len()] == b'\\'
            && key[..ancestor.len()].eq_ignore_ascii_case(ancestor)
}

/// Methods propagate the underlying registry error.
/// Deleting a missing key or value succeeds.
#[allow(
    clippy::missing_errors_doc,
    reason = "the trait's documentation says how its methods fail"
)]
pub trait Hive {
    /// Creates missing parents.
    fn set(&mut self, key: &str, name: &str, data: &Data) -> io::Result<()>;
    fn get(&self, key: &str, name: &str) -> io::Result<Option<Data>>;
    fn delete_value(&mut self, key: &str, name: &str) -> io::Result<()>;
    fn delete_tree(&mut self, key: &str) -> io::Result<()>;
    /// `None` means the key is missing.
    fn is_empty(&self, key: &str) -> io::Result<Option<bool>>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    /// A change requires an environment broadcast.
    pub path: bool,
}

#[derive(Debug, Default)]
struct Record {
    cli: Option<String>,
    values: Vec<Value>,
    /// Only the entry ned added. A pre-existing entry belongs to the user.
    path: Option<String>,
    /// The full `Path` value as written, including its registry type.
    path_written: Option<Data>,
    path_created: bool,
    /// Only the topmost new key of each chain.
    created: Vec<String>,
}

const CREATED_VALUE: &str = "Created";
const PATH_CREATED_VALUE: &str = "PathCreated";
const PATH_WRITTEN: &str = r"Environment\Path";
const VALUE_COUNT: &str = "ValueCount";

fn set_value_count(hive: &mut dyn Hive, count: usize) -> io::Result<()> {
    hive.set(RECORD, VALUE_COUNT, &Data::Text(count.to_string()))
}

fn missing_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        r"no ownership record for this Windows registration. Run ned --register --dry-run to list the entries. Remove only ned's values under HKCU\Software\Classes and App Paths\ned.exe, its user Path entry, the Start menu shortcut Ned.lnk and HKCU\Software\ned\register by hand",
    )
}

/// Keys and names come from the registration table. Only the data can contain line breaks.
impl Value {
    fn describe(&self) -> String {
        let name = if self.name.is_empty() {
            "(default)"
        } else {
            &self.name
        };
        let data = match &self.data {
            Data::Text(text) => format!("= {text}"),
            Data::Expand(text) => format!("= {text} (expanded)"),
            Data::Empty => "(no data)".to_owned(),
        };
        format!(r"HKCU\{} {name} {data}", self.key)
    }

    fn still_installed(&self, hive: &dyn Hive) -> io::Result<bool> {
        Ok(hive.get(&self.key, &self.name)?.as_ref() == Some(&self.data))
    }

    fn encoded(&self) -> Data {
        let (kind, text) = match &self.data {
            Data::Text(s) => ("REG_SZ", s.as_str()),
            Data::Expand(s) => ("REG_EXPAND_SZ", s.as_str()),
            Data::Empty => ("REG_NONE", ""),
        };
        Data::Text(format!("{}\n{}\n{kind}\n{text}", self.key, self.name))
    }

    fn decode(row: &str) -> io::Result<Self> {
        let mut fields = row.splitn(4, '\n');
        let key = fields.next().ok_or_else(missing_record)?.to_owned();
        let name = fields.next().ok_or_else(missing_record)?.to_owned();
        let kind = fields.next().ok_or_else(missing_record)?;
        let text = fields.next().ok_or_else(missing_record)?;
        let data = match kind {
            "REG_SZ" => Data::Text(text.to_owned()),
            "REG_EXPAND_SZ" => Data::Expand(text.to_owned()),
            "REG_NONE" if text.is_empty() => Data::Empty,
            _ => return Err(missing_record()),
        };
        Ok(Value { key, name, data })
    }

    fn same_slot(&self, other: &Self) -> bool {
        self.key.eq_ignore_ascii_case(&other.key) && self.name.eq_ignore_ascii_case(&other.name)
    }

    fn conflict(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already has a value for {}", self.key, self.name),
        )
    }
}

fn client(hive: &dyn Hive) -> io::Result<Option<String>> {
    match hive.get(RECORD, "Client")? {
        Some(Data::Text(cli)) if !cli.is_empty() => Ok(Some(cli)),
        None if hive.is_empty(RECORD)?.is_none() => Ok(None),
        _ => Err(missing_record()),
    }
}

fn read_record(hive: &dyn Hive) -> io::Result<Record> {
    let text = |name: &str| -> io::Result<Option<String>> {
        Ok(match hive.get(RECORD, name)? {
            Some(Data::Text(text) | Data::Expand(text)) => Some(text),
            _ => None,
        })
    };
    let cli = client(hive)?;
    let count = match hive.get(RECORD, VALUE_COUNT)? {
        Some(Data::Text(count)) => count.parse::<usize>().map_err(|_| missing_record())?,
        None if cli.is_none() => 0,
        _ => return Err(missing_record()),
    };
    let mut values = Vec::new();
    for index in 0..count {
        let Some(Data::Text(row)) = hive.get(RECORD, &format!("Value{index}"))? else {
            return Err(missing_record());
        };
        values.push(Value::decode(&row)?);
    }
    if hive.get(RECORD, &format!("Value{count}"))?.is_some() {
        return Err(missing_record());
    }
    Ok(Record {
        cli,
        values,
        path: text(PATH_VALUE)?,
        path_written: hive.get(RECORD, PATH_WRITTEN)?,
        path_created: text(PATH_CREATED_VALUE)?.is_some(),
        created: text(CREATED_VALUE)?
            .map(|keys| {
                keys.lines()
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Re-registering the same directory preserves its `Path` position.
/// A nontransactional hive keeps earlier writes on failure.
pub fn write(hive: &mut dyn Hive, plan: &Plan) -> io::Result<Changed> {
    use crate::autostart::windows::{RUN_KEY, VALUE_NAME, run_value};

    let mut record = read_record(hive)?;
    let path_before = user_path(hive)?;
    let dir = plan.dir().to_string_lossy().into_owned();
    if dir.contains(';') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a semicolon in a folder cannot be represented in Path",
        ));
    }
    let mut before = Vec::with_capacity(plan.values.len());
    for value in &plan.values {
        let current = hive.get(&value.key, &value.name)?;
        if let Some(data) = &current
            && !record
                .values
                .iter()
                .any(|old| old.same_slot(value) && &old.data == data)
        {
            return Err(if record.cli.is_none() {
                missing_record()
            } else {
                value.conflict()
            });
        }
        before.push(current);
    }
    let mut created = absent_keys(hive, plan)?;
    for key in &record.created {
        if touched(plan).any(|used| is_below(used, key)) {
            created.retain(|new| !is_below(new, key));
            created.push(key.clone());
        }
    }
    created.sort_unstable();
    hive.set(
        RECORD,
        "Client",
        &Data::Text(plan.cli.to_string_lossy().into_owned()),
    )?;
    hive.set(RECORD, CREATED_VALUE, &Data::Text(created.join("\n")))?;
    if record.cli.is_none() {
        set_value_count(hive, 0)?;
    }
    for (value, expected) in plan.values.iter().zip(before) {
        if hive.get(&value.key, &value.name)? != expected {
            return Err(value.conflict());
        }
        if expected.as_ref() != Some(&value.data) {
            install_value(hive, &mut record.values, value, expected.as_ref())?;
        }
    }
    erase_values(hive, &mut record, &plan.values)?;
    let path = update_path(hive, &record, path_before.as_ref(), Some(&dir))?;
    // Autostart is opt-in and the user may have edited the command.
    if let Some((_, old_gui)) = record.cli.as_deref().map(|old| installation(Path::new(old)))
        && let Ok(Some(Data::Text(current))) = hive.get(RUN_KEY, VALUE_NAME)
        && current != run_value(&plan.gui)
        && current == run_value(&old_gui)
    {
        hive.set(RUN_KEY, VALUE_NAME, &Data::Text(run_value(&plan.gui)))?;
    }
    Ok(Changed { path })
}

/// A nontransactional hive keeps earlier deletions on failure.
pub fn erase(hive: &mut dyn Hive, _plan: &Plan) -> io::Result<Changed> {
    erase_registration(hive, false)
}

fn user_path(hive: &dyn Hive) -> io::Result<Option<Data>> {
    match hive.get(ENVIRONMENT, PATH_VALUE)? {
        Some(Data::Empty) => Err(io::Error::new(io::ErrorKind::InvalidData, "Path is not a string")),
        path => Ok(path),
    }
}

fn removal_record(hive: &dyn Hive) -> io::Result<Record> {
    let record = read_record(hive)?;
    if record.cli.is_none() {
        return Err(missing_record());
    }
    Ok(record)
}

fn nothing_to_remove() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "no matching registration entries to remove",
    )
}

#[cfg(any(windows, test))]
fn describe_removal(hive: &dyn Hive, shortcut: Option<&Path>) -> io::Result<Vec<String>> {
    let record = removal_record(hive)?;
    let path = user_path(hive)?;
    let mut lines = Vec::new();
    for value in &record.values {
        if value.still_installed(hive)? {
            lines.push(value.describe());
        }
    }
    let entries: Vec<_> = path_entries(path.as_ref()).collect();
    if let Some(at) = owned_entry(&record, &entries) {
        lines.push(format!(r"HKCU\{ENVIRONMENT} {PATH_VALUE} -= {}", entries[at]));
    }
    if let Some(link) = shortcut {
        lines.push(format!("Start menu: {}", crate::path::shown(link)));
    }
    if lines.is_empty() {
        return Err(nothing_to_remove());
    }
    Ok(lines)
}

fn erase_registration(hive: &mut dyn Hive, shortcut: bool) -> io::Result<Changed> {
    let mut record = removal_record(hive)?;
    let path_before = user_path(hive)?;
    let removed = erase_values(hive, &mut record, &[])?;
    let path = update_path(hive, &record, path_before.as_ref(), None)?;
    for name in [
        "Client",
        VALUE_COUNT,
        CREATED_VALUE,
        "Shortcut",
        "ShortcutContents",
    ] {
        hive.delete_value(RECORD, name)?;
    }
    prune(hive, RECORD, &record.created)?;
    if !(removed || path || shortcut) {
        return Err(nothing_to_remove());
    }
    Ok(Changed { path })
}

/// Journal a value immediately after writing it. Updating in place also avoids
/// deleting and re-creating the same key in one registry transaction.
fn install_value(
    hive: &mut dyn Hive,
    values: &mut Vec<Value>,
    value: &Value,
    before: Option<&Data>,
) -> io::Result<()> {
    let index = values
        .iter()
        .position(|old| old.same_slot(value))
        .unwrap_or(values.len());
    hive.set(&value.key, &value.name, &value.data)?;
    let row = format!("Value{index}");
    let journal = hive.set(RECORD, &row, &value.encoded()).and_then(|()| {
        if index == values.len()
            && let Err(err) = set_value_count(hive, index + 1)
        {
            hive.delete_value(RECORD, &row)?;
            return Err(err);
        }
        Ok(())
    });
    if let Err(err) = journal {
        // Windows rolls back the transaction. A nontransactional hive needs
        // the recorded state restored if this last write still belongs to us.
        if hive.get(&value.key, &value.name)?.as_ref() == Some(&value.data) {
            match before {
                Some(data) => hive.set(&value.key, &value.name, data)?,
                None => hive.delete_value(&value.key, &value.name)?,
            }
        }
        return Err(err);
    }
    if index == values.len() {
        values.push(value.clone());
    } else {
        values[index] = value.clone();
    }
    Ok(())
}

/// Keep journal indices contiguous so `read_record` can find every surviving value.
fn erase_values(hive: &mut dyn Hive, record: &mut Record, keep: &[Value]) -> io::Result<bool> {
    let mut removed = false;
    for index in (0..record.values.len()).rev() {
        let value = &record.values[index];
        if keep.iter().any(|new| new.same_slot(value)) {
            continue;
        }
        if value.still_installed(hive)? {
            hive.delete_value(&value.key, &value.name)?;
            removed = true;
        }
        prune(hive, &value.key, &record.created)?;
        record.values.swap_remove(index);
        if let Some(last) = record.values.get(index) {
            hive.set(RECORD, &format!("Value{index}"), &last.encoded())?;
        }
        hive.delete_value(RECORD, &format!("Value{}", record.values.len()))?;
        set_value_count(hive, record.values.len())?;
    }
    Ok(removed)
}

fn touched(plan: &Plan) -> impl Iterator<Item = &str> {
    plan.values.iter().map(|v| v.key.as_str()).chain([RECORD])
}

fn absent_keys(hive: &dyn Hive, plan: &Plan) -> io::Result<Vec<String>> {
    let mut created: Vec<String> = Vec::new();
    for key in touched(plan) {
        let mut top = None;
        let mut at = key;
        while !ROOTS.iter().any(|root| root.eq_ignore_ascii_case(at)) && hive.is_empty(at)?.is_none() {
            top = Some(at);
            match at.rfind('\\') {
                Some(end) => at = &at[..end],
                None => break,
            }
        }
        if let Some(top) = top
            && !created.iter().any(|done| is_below(top, done))
        {
            created.retain(|done| !is_below(done, top));
            created.push(top.to_owned());
        }
    }
    Ok(created)
}

fn prune(hive: &mut dyn Hive, key: &str, created: &[String]) -> io::Result<()> {
    let mut key = key;
    while created.iter().any(|top| is_below(key, top)) {
        match hive.is_empty(key)? {
            Some(true) => hive.delete_tree(key)?,
            Some(false) => return Ok(()),
            None => {}
        }
        match key.rfind('\\') {
            Some(at) => key = &key[..at],
            None => return Ok(()),
        }
    }
    Ok(())
}

fn path_entries(path: Option<&Data>) -> impl Iterator<Item = &str> {
    let text = match path {
        Some(Data::Text(text) | Data::Expand(text)) => text.as_str(),
        _ => "",
    };
    text.split(';')
}

/// Only the exact entry recorded in the Path we wrote belongs to ned.
fn owned_entry(record: &Record, entries: &[&str]) -> Option<usize> {
    let entry = record.path.as_deref()?;
    path_entries(record.path_written.as_ref()).find(|old| *old == entry)?;
    entries.iter().position(|e| *e == entry)
}

/// Preserve the user's other edits, including the current registry string type.
fn update_path(
    hive: &mut dyn Hive,
    record: &Record,
    before: Option<&Data>,
    dir: Option<&str>,
) -> io::Result<bool> {
    let mut entries: Vec<_> = path_entries(before).collect();
    let mut created = before.is_none();
    let mut removed = false;
    if let Some(at) = owned_entry(record, &entries) {
        if dir.is_some_and(|dir| same_dir(entries[at], dir)) {
            return Ok(false);
        }
        entries.remove(at);
        removed = true;
        created = record.path_created;
    }
    let add = dir.filter(|dir| !entries.iter().any(|e| same_dir(e, dir)));
    if let Some(dir) = add {
        if entries == [""] {
            entries.clear();
        }
        // Keep a trailing separator.
        let at = entries.len() - usize::from(entries.last() == Some(&""));
        entries.insert(at, dir);
    }
    if removed || add.is_some() {
        let text = entries.join(";");
        if hive.get(ENVIRONMENT, PATH_VALUE)?.as_ref() != before {
            return Err(io::Error::other("Path changed during registration"));
        }
        if text.is_empty() && created {
            hive.delete_value(ENVIRONMENT, PATH_VALUE)?;
        } else {
            let data = if matches!(before, Some(Data::Text(_))) {
                Data::Text(text)
            } else {
                Data::Expand(text)
            };
            hive.set(ENVIRONMENT, PATH_VALUE, &data)?;
            if let Some(dir) = add {
                hive.set(RECORD, PATH_WRITTEN, &data)?;
                hive.set(RECORD, PATH_VALUE, &Data::Text(dir.to_owned()))?;
                if created {
                    hive.set(RECORD, PATH_CREATED_VALUE, &Data::Text("1".to_owned()))?;
                } else {
                    hive.delete_value(RECORD, PATH_CREATED_VALUE)?;
                }
                return Ok(true);
            }
        }
    }
    for name in [PATH_VALUE, PATH_CREATED_VALUE, PATH_WRITTEN] {
        hive.delete_value(RECORD, name)?;
    }
    Ok(removed)
}

fn same_dir(a: &str, b: &str) -> bool {
    let trim = |s: &str| s.trim().trim_end_matches(['\\', '/']).to_lowercase();
    !a.trim().is_empty() && trim(a) == trim(b)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryHive {
    pub keys: BTreeMap<String, BTreeMap<String, Data>>,
}

impl MemoryHive {
    fn create(&mut self, key: &str) {
        let key = key.to_lowercase();
        let mut at = 0;
        while let Some(next) = key[at..].find('\\') {
            self.keys.entry(key[..at + next].to_owned()).or_default();
            at += next + 1;
        }
        self.keys.entry(key).or_default();
    }
}

impl Hive for MemoryHive {
    fn set(&mut self, key: &str, name: &str, data: &Data) -> io::Result<()> {
        self.create(key);
        if let Some(values) = self.keys.get_mut(&key.to_lowercase()) {
            values.insert(name.to_lowercase(), data.clone());
        }
        Ok(())
    }

    fn get(&self, key: &str, name: &str) -> io::Result<Option<Data>> {
        Ok(self
            .keys
            .get(&key.to_lowercase())
            .and_then(|values| values.get(&name.to_lowercase()))
            .cloned())
    }

    fn delete_value(&mut self, key: &str, name: &str) -> io::Result<()> {
        if let Some(values) = self.keys.get_mut(&key.to_lowercase()) {
            values.remove(&name.to_lowercase());
        }
        Ok(())
    }

    fn delete_tree(&mut self, key: &str) -> io::Result<()> {
        let key = key.to_lowercase();
        self.keys.retain(|existing, _| !is_below(existing, &key));
        Ok(())
    }

    fn is_empty(&self, key: &str) -> io::Result<Option<bool>> {
        let key = key.to_lowercase();
        let Some(values) = self.keys.get(&key) else {
            return Ok(None);
        };
        let children = self
            .keys
            .keys()
            .any(|other| other != &key && is_below(other, &key));
        Ok(Some(values.is_empty() && !children))
    }
}

fn refused(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.to_owned())
}

pub fn register(cli: &Path, scope: &Scope) -> io::Result<PathBuf> {
    guard(scope)?;
    let plan = plan(cli);
    imp::register(&plan, scope)
}

/// Outside Windows the preview shows an example registration.
pub fn preview_unregister(cli: &Path, scope: &Scope) -> io::Result<Vec<String>> {
    imp::preview_unregister(cli, scope)
}

/// Removes the last recorded registration from `scope`, even when invoked from another copy.
pub fn unregister(cli: &Path, scope: &Scope) -> io::Result<()> {
    guard(scope)?;
    let plan = plan(cli);
    imp::unregister(&plan, scope)
}

pub fn start_menu(scope: &Scope) -> Option<PathBuf> {
    match scope {
        Scope::User => imp::start_menu(),
        Scope::Scratch { start_menu, .. } => Some(start_menu.clone()),
    }
}

fn guard(scope: &Scope) -> io::Result<()> {
    if *scope == Scope::User && test_guard_armed() {
        return Err(refused("the user's registration is never changed in tests"));
    }
    Ok(())
}

#[cfg(windows)]
use self::windows as imp;

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::path::{Path, PathBuf};

    use super::{Plan, Scope, refused};

    const ONLY: &str = "ned --register and --unregister are Windows's (the zip's); \
                        other systems install from their own packages";

    pub(super) fn register(_plan: &Plan, _scope: &Scope) -> io::Result<PathBuf> {
        Err(refused(ONLY))
    }

    pub(super) fn unregister(_plan: &Plan, _scope: &Scope) -> io::Result<()> {
        Err(refused(ONLY))
    }

    pub(super) fn preview_unregister(cli: &Path, scope: &Scope) -> io::Result<Vec<String>> {
        Ok(super::plan(cli).describe(super::start_menu(scope).as_deref()))
    }

    pub(super) fn start_menu() -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe() -> PathBuf {
        PathBuf::from(r"C:\Users\Me\Apps\ned 0.1\ned.exe")
    }

    fn users_hive() -> MemoryHive {
        let mut hive = MemoryHive::default();
        let text = |s: &str| Data::Text(s.to_owned());
        hive.set(r"Software\Classes\.txt", "", &text("txtfile")).unwrap();
        hive.set(
            r"Software\Classes\.txt\OpenWithProgids",
            "Other.txt",
            &Data::Empty,
        )
        .unwrap();
        hive.set(r"Software\Classes\Applications\code.exe", "", &text("code"))
            .unwrap();
        hive.set(
            r"Software\Microsoft\Windows\CurrentVersion\Run",
            "OneDrive",
            &text("onedrive.exe"),
        )
        .unwrap();
        hive.set(
            ENVIRONMENT,
            PATH_VALUE,
            &Data::Expand(r"%USERPROFILE%\bin;C:\tools;".to_owned()),
        )
        .unwrap();
        hive.set(ENVIRONMENT, "TEMP", &text(r"C:\Temp")).unwrap();
        for key in [
            r"Software\Classes\.rs",
            r"Software\Microsoft\Windows\CurrentVersion\App Paths",
        ] {
            hive.set(key, "", &Data::Empty).unwrap();
            hive.delete_value(key, "").unwrap();
        }
        hive
    }

    #[test]
    fn registering_an_update_moves_only_the_generated_login_command() {
        use crate::autostart::windows::{RUN_KEY, VALUE_NAME, run_value};

        let old = plan(&exe());
        let new = plan(Path::new(r"D:\Apps\ned.exe"));
        let edited = format!("{} -Q", run_value(&old.gui));
        for (before, after) in [
            (run_value(&old.gui), run_value(&new.gui)),
            (edited.clone(), edited),
        ] {
            let mut hive = users_hive();
            write(&mut hive, &old).unwrap();
            hive.set(RUN_KEY, VALUE_NAME, &Data::Text(before)).unwrap();
            write(&mut hive, &new).unwrap();
            assert_eq!(hive.get(RUN_KEY, VALUE_NAME).unwrap(), Some(Data::Text(after)));
        }
    }

    #[test]
    fn unrecorded_or_changed_registry_values_are_never_claimed() {
        let p = plan(&exe());
        let mut hive = users_hive();
        hive.set(APP_PATH, "", &Data::Text("other".into())).unwrap();
        let before = hive.clone();
        assert!(erase(&mut hive, &p).is_err());
        assert_eq!(hive, before);
        assert!(write(&mut hive, &p).is_err());
        assert_eq!(hive, before);
        let mut hive = users_hive();
        write(&mut hive, &p).unwrap();
        let other = Data::Text("user".into());
        hive.set(APP_PATH, "", &other).unwrap();
        hive.set(APP_PATH, "Other", &other).unwrap();
        erase(&mut hive, &p).unwrap();
        assert_eq!(hive.get(APP_PATH, "").unwrap(), Some(other.clone()));
        assert_eq!(hive.get(APP_PATH, "Other").unwrap(), Some(other));
    }

    #[test]
    fn a_gap_in_the_journal_refuses_both_commands_before_any_changes() {
        let p = plan(&exe());
        for index in [0, p.values.len() / 2, p.values.len() - 1] {
            let mut hive = users_hive();
            write(&mut hive, &p).unwrap();
            hive.delete_value(RECORD, &format!("Value{index}")).unwrap();
            let before = hive.clone();
            erase(&mut hive, &p).unwrap_err();
            write(&mut hive, &p).unwrap_err();
            assert_eq!(hive, before);
        }
    }

    struct FaultHive {
        hive: MemoryHive,
        fail_at: Option<(String, String)>,
        change_at_install: bool,
    }

    impl Hive for FaultHive {
        fn set(&mut self, key: &str, name: &str, data: &Data) -> io::Result<()> {
            if self.fail_at.as_ref().is_some_and(|(k, n)| key == k && name == n) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            if self.change_at_install && key == RECORD && name == "Client" {
                self.hive.set(APP_PATH, "", &Data::Text("changed".into()))?;
            }
            self.hive.set(key, name, data)
        }

        fn get(&self, key: &str, name: &str) -> io::Result<Option<Data>> {
            self.hive.get(key, name)
        }

        fn delete_value(&mut self, key: &str, name: &str) -> io::Result<()> {
            self.hive.delete_value(key, name)
        }

        fn delete_tree(&mut self, key: &str) -> io::Result<()> {
            self.hive.delete_tree(key)
        }

        fn is_empty(&self, key: &str) -> io::Result<Option<bool>> {
            self.hive.is_empty(key)
        }
    }

    #[test]
    fn a_partial_registration_can_only_remove_completed_writes() {
        let plan = plan(&exe());
        let failed = &plan.values[4];
        let last = plan.values.last().unwrap();
        for failure in [
            (failed.key.clone(), failed.name.clone()),
            (RECORD.into(), "Value4".into()),
        ] {
            let mut hive = FaultHive {
                hive: users_hive(),
                fail_at: Some(failure),
                change_at_install: false,
            };
            assert_eq!(
                write(&mut hive, &plan).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(read_record(&hive).unwrap().values, plan.values[..4]);
            assert_eq!(hive.get(&failed.key, &failed.name).unwrap(), None);
            hive.set(&last.key, &last.name, &Data::Empty).unwrap();
            erase(&mut hive, &plan).unwrap();
            assert_eq!(hive.get(&last.key, &last.name).unwrap(), Some(Data::Empty));
            assert_eq!(hive.get(&plan.values[0].key, "").unwrap(), None);
        }
    }

    #[test]
    fn a_change_between_preflight_and_installation_is_never_overwritten() {
        let plan = plan(&exe());
        let mut hive = FaultHive {
            hive: users_hive(),
            fail_at: None,
            change_at_install: false,
        };
        write(&mut hive, &plan).unwrap();
        hive.change_at_install = true;
        assert_eq!(
            write(&mut hive, &plan).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            hive.get(APP_PATH, "").unwrap(),
            Some(Data::Text("changed".into()))
        );
        erase(&mut hive, &plan).unwrap();
        assert_eq!(
            hive.get(APP_PATH, "").unwrap(),
            Some(Data::Text("changed".into()))
        );
    }

    #[test]
    fn unregister_removes_only_our_entry_from_a_retyped_path() {
        let mut hive = users_hive();
        let p = plan(&exe());
        let Some(Data::Expand(before)) = hive.get(ENVIRONMENT, PATH_VALUE).unwrap() else {
            panic!("expected REG_EXPAND_SZ")
        };
        write(&mut hive, &p).unwrap();
        let written = hive.get(ENVIRONMENT, PATH_VALUE).unwrap();
        assert_eq!(read_record(&hive).unwrap().path_written, written);
        let Some(Data::Expand(text)) = written else {
            panic!("expected REG_EXPAND_SZ")
        };
        let edited = Data::Text(text);
        hive.set(ENVIRONMENT, PATH_VALUE, &edited).unwrap();
        write(&mut hive, &p).unwrap();
        assert!(erase(&mut hive, &p).unwrap().path);
        assert_eq!(
            hive.get(ENVIRONMENT, PATH_VALUE).unwrap(),
            Some(Data::Text(before))
        );
    }

    #[test]
    fn a_path_entry_of_the_users_own_stays() {
        let mut hive = users_hive();
        hive.set(
            ENVIRONMENT,
            PATH_VALUE,
            &Data::Text(r"c:\users\me\apps\ned 0.1\;C:\tools".to_owned()),
        )
        .unwrap();
        let before = hive.clone();
        let changed = write(&mut hive, &plan(&exe())).unwrap();
        assert!(!changed.path, "the directory was on the Path already");
        let preview = describe_removal(&hive, None).unwrap();
        assert!(
            !preview
                .iter()
                .any(|line| line.starts_with(r"HKCU\Environment Path"))
        );
        assert_eq!(
            hive.get(ENVIRONMENT, PATH_VALUE).unwrap(),
            before.get(ENVIRONMENT, PATH_VALUE).unwrap()
        );
        let changed = erase(&mut hive, &plan(&exe())).unwrap();
        assert!(!changed.path, "the user's own entry stays");
        assert_eq!(hive, before);
    }
}
