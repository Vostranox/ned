// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Nothing in `.ned/project.toml` applies before first trust, even safe keys.
//! Pin unsafe settings, task commands and working directories. Pin `project.lua` by its bytes.
//! All names of one project share a snapshot and Lua unit.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{Either, select, try_join};
use ned_base::{BufferId, CancelToken, ModeId, OptionId, SubId, UnitId};
use serde::Serialize;
use serde_json::Value as Json;
use tokio::sync::{mpsc, oneshot};
use xxhash_rust::xxh3::xxh3_128;

use crate::CmdError;
use crate::buffer::BufferKind;
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::edit_session::CancelOnDrop;
use crate::editor::Editor;
use crate::event::{EventKind, Scope, Subscription};
use crate::files::visit::resolve_path;
use crate::option::store::{self, SetRequest};
use crate::option::{OptFlags, OptScope, OptType, Source};
use crate::project::ask::{self, Ready, Use};
use crate::project::root::{absolute, cached_root, dir_name, find_root, normalize, wait_for};
use crate::project::trust::{self, Changed, RepositoryPrograms, Rooted, TrustState};
use crate::project::{ProjectRoot, sha256};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::session::recipe::value_from_json;
use crate::value::{Callback, Handle, Value};

pub const CONFIG_FILE: &str = ".ned/project.toml";

pub const LUA_FILE: &str = ".ned/project.lua";

const FORMAT: i64 = 1;

pub const LOADED_EVENT: &str = "project.loaded";

crate::declare_options! {
    /// How much of a project's `.ned/` configuration applies once you trusted it: `off` (nothing, and
    /// nothing is asked), `safe_only` (the safe keys and the tasks), `trusted` (also the unsafe keys and
    /// `project.lua`).
    pub PROJECT_SETTINGS: Arc<str> = "project.settings", default Arc::from("trusted"), scopes GLOBAL,
        type OptType::Enum(Arc::from([Arc::from("off"), Arc::from("safe_only"), Arc::from("trusted")]));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub name: Arc<str>,
    pub cmd: Arc<str>,
    /// Where it runs, relative to the root (`None`: the root).
    pub dir: Option<PathBuf>,
    /// The first and the last line of its table in `project.toml`, 1-based, which the picker previews.
    pub lines: Option<(u32, u32)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectConfig {
    pub name: Option<Arc<str>>,
    pub options: Vec<(Arc<str>, Json)>,
    pub mode_options: Vec<(Arc<str>, Arc<str>, Json)>,
    pub tasks: Vec<Task>,
    pub external_roots: Vec<PathBuf>,
    pub programs: UnsafePart,
    pub warnings: Vec<String>,
}

impl ProjectConfig {
    pub fn external_dirs(&self, root: &Path) -> Vec<PathBuf> {
        self.external_roots
            .iter()
            .map(|dir| normalize(&resolve_path(root, dir)))
            .collect()
    }
}

/// What the trust pin of `project.toml` covers of a task: the command it runs and where, not its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TaskRun {
    pub cmd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct UnsafePart {
    /// Options without `SAFE`: `name` for `[options]`, `mode.<m>.<name>` for a mode's.
    pub options: BTreeMap<String, Json>,
    pub lsp: BTreeMap<String, Json>,
    pub formatter: BTreeMap<String, Json>,
    pub checker: BTreeMap<String, Json>,
    pub env: BTreeMap<String, String>,
    /// Omitting the empty list preserves pins that lack the `tasks` key.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<TaskRun>,
}

impl UnsafePart {
    pub fn same_but_tasks(&self, other: &UnsafePart) -> bool {
        let UnsafePart {
            options,
            lsp,
            formatter,
            checker,
            env,
            tasks: _,
        } = self;
        (options, lsp, formatter, checker, env)
            == (
                &other.options,
                &other.lsp,
                &other.formatter,
                &other.checker,
                &other.env,
            )
    }

    pub fn is_empty(&self) -> bool {
        self.options.is_empty()
            && self.lsp.is_empty()
            && self.formatter.is_empty()
            && self.checker.is_empty()
            && self.env.is_empty()
            && self.tasks.is_empty()
    }

    pub fn items(&self) -> Vec<String> {
        let tables = [
            ("lsp", &self.lsp),
            ("formatter", &self.formatter),
            ("checker", &self.checker),
        ];
        let mut items: Vec<String> = tables
            .iter()
            .flat_map(|(prefix, table)| table.keys().map(move |k| format!("{prefix}.{k}")))
            .collect();
        if !self.env.is_empty() {
            items.push("env".to_owned());
        }
        if !self.tasks.is_empty() {
            items.push("tasks".to_owned());
        }
        items.extend(self.options.keys().map(|k| format!("options.{k}")));
        items
    }

    /// The pin hashes canonical JSON with fields in declaration order, sorted map keys and no extra spaces.
    /// The entries' objects are sorted here, so the pin does not depend on where they came from nor on
    /// serde_json's `preserve_order` feature.
    pub fn canonical(&self) -> String {
        let mut part = self.clone();
        for table in [
            &mut part.options,
            &mut part.lsp,
            &mut part.formatter,
            &mut part.checker,
        ] {
            table.values_mut().for_each(Json::sort_all_objects);
        }
        serde_json::to_string(&part).unwrap_or_default()
    }

    pub fn digest(&self) -> String {
        sha256::hex(self.canonical().as_bytes())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Lsp,
    Formatter,
    Checker,
}

impl Table {
    pub fn name(self) -> &'static str {
        match self {
            Table::Lsp => "lsp",
            Table::Formatter => "formatter",
            Table::Checker => "checker",
        }
    }
}

impl UnsafePart {
    pub fn table(&self, table: Table) -> &BTreeMap<String, Json> {
        match table {
            Table::Lsp => &self.lsp,
            Table::Formatter => &self.formatter,
            Table::Checker => &self.checker,
        }
    }

    /// Pass the mode before the language so mode-specific overrides win.
    pub fn program<'a, K: AsRef<str>>(&'a self, table: Table, keys: &'a [K]) -> Option<(&'a str, &'a Json)> {
        let entries = self.table(table);
        keys.iter()
            .find_map(|key| entries.get(key.as_ref()).map(|entry| (key.as_ref(), entry)))
    }

    pub fn variables(&self) -> Vec<(OsString, Option<OsString>)> {
        self.env
            .iter()
            .map(|(name, value)| (OsString::from(name), Some(OsString::from(value))))
            .collect()
    }
}

/// A string names one executable. Use an array for arguments.
pub fn argv(entry: &Json) -> Option<Vec<&str>> {
    let argv: Vec<&str> = match entry.get("cmd")? {
        Json::String(program) => vec![program.as_str()],
        Json::Array(words) => words.iter().map(Json::as_str).collect::<Option<_>>()?,
        _ => return None,
    };
    (!argv.is_empty()).then_some(argv)
}

fn json_of(value: toml::Value) -> Json {
    serde_json::to_value(value).unwrap_or(Json::Null)
}

fn programs(value: toml::Value, key: &str, warnings: &mut Vec<String>) -> BTreeMap<String, Json> {
    match value {
        toml::Value::Table(table) => table.into_iter().map(|(k, v)| (k, json_of(v))).collect(),
        _ => {
            warnings.push(format!("`{key}` is not a table"));
            BTreeMap::new()
        }
    }
}

fn tasks(value: toml::Value, source: &str, warnings: &mut Vec<String>) -> Vec<Task> {
    let toml::Value::Array(items) = value else {
        warnings.push("`tasks` is not an array of tables".to_owned());
        return Vec::new();
    };
    let lines = task_lines(source);
    let mut out = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        let text = |key: &str| item.get(key).and_then(toml::Value::as_str).map(Arc::from);
        match (text("name"), text("cmd")) {
            (Some(name), Some(cmd)) => out.push(Task {
                name,
                cmd,
                dir: item.get("dir").and_then(toml::Value::as_str).map(PathBuf::from),
                lines: lines.get(i).copied(),
            }),
            _ => warnings.push(format!("task {}: give `name` and `cmd`", i + 1)),
        }
    }
    out
}

fn directories(value: toml::Value, warnings: &mut Vec<String>) -> Vec<PathBuf> {
    let toml::Value::Array(items) = value else {
        warnings.push("`external_roots` is not a list of directories".to_owned());
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for item in items {
        match item {
            toml::Value::String(dir) => dirs.push(PathBuf::from(dir)),
            _ => warnings.push("`external_roots` holds a value that is not a directory's name".to_owned()),
        }
    }
    dirs
}

fn task_lines(text: &str) -> Vec<(u32, u32)> {
    let Ok(doc) = toml::de::DeTable::parse(text) else {
        return Vec::new();
    };
    let Some(toml::de::DeValue::Array(items)) = doc.get_ref().get("tasks").map(|v| v.get_ref()) else {
        return Vec::new();
    };
    let line = |at: usize| {
        let before = text.get(..at).unwrap_or(text);
        u32::try_from(before.matches('\n').count() + 1).unwrap_or(u32::MAX)
    };
    items
        .iter()
        .map(|item| {
            let span = item.span();
            let end = match item.get_ref() {
                toml::de::DeValue::Table(table) => table
                    .iter()
                    .map(|(key, value)| key.span().end.max(value.span().end))
                    .fold(span.end, usize::max),
                _ => span.end,
            };
            (line(span.start), line(end.saturating_sub(1).max(span.start)))
        })
        .collect()
}

fn mode_options(value: toml::Value, warnings: &mut Vec<String>) -> Vec<(Arc<str>, Arc<str>, Json)> {
    let toml::Value::Table(modes) = value else {
        warnings.push("`mode` is not a table".to_owned());
        return Vec::new();
    };
    let mut out = Vec::new();
    for (mode, section) in modes {
        let toml::Value::Table(section) = section else {
            warnings.push(format!("`mode.{mode}` is not a table"));
            continue;
        };
        for (key, value) in section {
            match (key.as_str(), value) {
                ("options", toml::Value::Table(options)) => {
                    out.extend(
                        options.into_iter().map(|(name, v)| {
                            (Arc::from(mode.as_str()), Arc::from(name.as_str()), json_of(v))
                        }),
                    );
                }
                (other, _) => warnings.push(format!("unknown key `mode.{mode}.{other}`")),
            }
        }
    }
    out
}

fn env(value: toml::Value, warnings: &mut Vec<String>) -> BTreeMap<String, String> {
    let toml::Value::Table(env) = value else {
        warnings.push("`env` is not a table".to_owned());
        return BTreeMap::new();
    };
    env.into_iter()
        .map(|(name, v)| match v {
            toml::Value::String(s) => (name, s),
            other => (name, other.to_string()),
        })
        .collect()
}

/// TOML allows `[format.<m>]` only without `format = 1`. Versioned files use `[formatter.<m>]`.
pub fn parse(text: &str) -> Result<ProjectConfig, String> {
    let table: toml::Table = toml::from_str(text).map_err(|err| err.to_string())?;
    let mut config = ProjectConfig::default();
    let warnings = &mut config.warnings;
    for (key, value) in table {
        match key.as_str() {
            "format" => match value {
                toml::Value::Integer(n) if n > FORMAT => {
                    return Err(format!("format {n} is newer than this ned reads ({FORMAT})"));
                }
                toml::Value::Integer(_) => {}
                table @ toml::Value::Table(_) => {
                    config.programs.formatter = programs(table, "format", warnings);
                }
                _ => warnings.push("`format` is not a number".to_owned()),
            },
            "name" => match value {
                toml::Value::String(name) => config.name = Some(Arc::from(name)),
                _ => warnings.push("`name` is not a string".to_owned()),
            },
            "options" => match value {
                toml::Value::Table(options) => config.options.extend(
                    options
                        .into_iter()
                        .map(|(name, v)| (Arc::from(name.as_str()), json_of(v))),
                ),
                _ => warnings.push("`options` is not a table".to_owned()),
            },
            "mode" => config.mode_options = mode_options(value, warnings),
            "tasks" => config.tasks = tasks(value, text, warnings),
            "external_roots" => config.external_roots = directories(value, warnings),
            "lsp" => config.programs.lsp = programs(value, "lsp", warnings),
            "formatter" => config.programs.formatter = programs(value, "formatter", warnings),
            "checker" => config.programs.checker = programs(value, "checker", warnings),
            "env" => config.programs.env = env(value, warnings),
            other => warnings.push(format!("unknown key `{other}`")),
        }
    }
    config.programs.tasks = config
        .tasks
        .iter()
        .map(|task| TaskRun {
            cmd: task.cmd.to_string(),
            dir: task.dir.clone(),
        })
        .collect();
    Ok(config)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub option: OptionId,
    pub mode: Option<ModeId>,
    pub value: Value,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Classified {
    pub safe: Vec<Setting>,
    pub trusted_only: Vec<Setting>,
    pub unsafe_part: UnsafePart,
    pub warnings: Vec<String>,
}

pub fn classify(ed: &Editor, config: &ProjectConfig) -> Classified {
    let mut out = Classified {
        unsafe_part: config.programs.clone(),
        warnings: config.warnings.clone(),
        ..Classified::default()
    };
    let entries = config
        .options
        .iter()
        .map(|(name, v)| (None, name, v))
        .chain(config.mode_options.iter().map(|(m, name, v)| (Some(m), name, v)));
    for (mode_name, name, json) in entries {
        if name.as_ref() == PROJECT_SETTINGS.name {
            out.warnings.push(format!("`{name}` can only be set globally"));
            continue;
        }
        let Some(option) = ed.reg.options.id(name) else {
            out.warnings.push(format!("unknown option `{name}`"));
            continue;
        };
        let mode = match mode_name.map(|m| (m, crate::mode::named(ed, m))) {
            Some((_, Some(id))) => Some(id),
            Some((m, None)) => {
                out.warnings.push(format!("unknown mode `{m}`"));
                continue;
            }
            None => None,
        };
        let setting = Setting {
            option,
            mode,
            value: value_from_json(json),
        };
        let def = ed.reg.options.get(option);
        let mut named = Vec::new();
        if let Some(def) = def {
            def.ty.mode_names(&setting.value, &mut named);
        }
        for m in named {
            if crate::mode::named(ed, m).is_none() {
                out.warnings.push(format!("unknown mode `{m}`"));
            }
        }
        let safe = def.is_some_and(|def| def.flags.contains(OptFlags::SAFE));
        if safe {
            out.safe.push(setting);
        } else {
            let key = match mode_name {
                Some(m) => format!("mode.{m}.{name}"),
                None => name.to_string(),
            };
            out.unsafe_part.options.insert(key, json.clone());
            out.trusted_only.push(setting);
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Trust pins use the resolved root so aliases share a decision.
    pub canonical: PathBuf,
    pub toml: Option<Arc<str>>,
    pub config: Option<Result<ProjectConfig, String>>,
    pub lua: Option<Arc<str>>,
    number: u64,
}

impl Snapshot {
    fn same_text(&self, other: &Snapshot) -> bool {
        (&self.toml, &self.lua) == (&other.toml, &other.lua)
    }

    fn holds(&self, file: &str, bytes: Option<u128>) -> bool {
        let text = if file == CONFIG_FILE {
            &self.toml
        } else {
            &self.lua
        };
        text.as_ref().map(|text| xxh3_128(text.as_bytes())) == bytes
    }
}

#[derive(Clone, Debug, Default)]
pub struct ProjectFiles {
    /// The root as `find_root` found it: the key of the option store's project scopes.
    pub root: PathBuf,
    /// This name may be untrusted. Use [`name()`] for display.
    pub name: Arc<str>,
    pub snapshot: Arc<Snapshot>,
}

impl ProjectFiles {
    pub fn parsed(&self) -> Option<&ProjectConfig> {
        self.snapshot.config.as_ref()?.as_ref().ok()
    }

    /// The configured tasks, whatever `project.settings` says ([`offered_tasks`] heeds it).
    pub fn tasks(&self) -> &[Task] {
        self.parsed().map_or(&[], |c| &c.tasks)
    }
}

/// After a wait, recheck the root and text in the update that acts on them.
pub fn is_current(ed: &Editor, files: &ProjectFiles) -> bool {
    ed.ext.get::<Projects>().is_some_and(|projects| {
        let name = projects.names.get(&files.root);
        name.is_some_and(|name| name.canonical == files.snapshot.canonical)
            && projects
                .current(&files.snapshot.canonical)
                .is_some_and(|now| now.same_text(&files.snapshot))
    })
}

/// The question was about the canonical project. If its last name moved, the pin can still be
/// recorded for exactly what was shown. Nothing of that project applies until another visit.
pub(super) fn can_answer(ed: &Editor, files: &ProjectFiles) -> bool {
    let root = &files.snapshot.canonical;
    ed.ext.get::<Projects>().is_some_and(|projects| {
        !projects.by_root.contains_key(root)
            || projects
                .current(root)
                .is_some_and(|now| now.same_text(&files.snapshot))
    })
}

pub fn offered_tasks<'a>(ed: &Editor, files: &'a ProjectFiles) -> &'a [Task] {
    if tasks_apply(ed, files) {
        files.tasks()
    } else {
        &[]
    }
}

fn applied<'a>(ed: &'a Editor, root: &Path) -> Option<&'a Applied> {
    Some(&ed.ext.get::<Projects>()?.names.get(root)?.applied)
}

/// Safe keys can still apply while tasks await trust. Check [`tasks_apply`] before running them.
pub fn applies(ed: &Editor, root: &Path) -> bool {
    applied(ed, root).is_some_and(|applied| applied.accepted)
}

pub fn tasks_apply(ed: &Editor, files: &ProjectFiles) -> bool {
    is_current(ed, files)
        && applied(ed, &files.root).is_some_and(|applied| applied.accepted && applied.changed.is_none())
}

pub fn changed(ed: &Editor, dir: &Path) -> Option<Changed> {
    applied(ed, &files_of(ed, dir)?.root)?.changed
}

pub fn name(ed: &Editor, files: &ProjectFiles) -> Arc<str> {
    if applies(ed, &files.root) {
        Arc::clone(&files.name)
    } else {
        dir_name(&files.root)
    }
}

#[derive(Default)]
struct Projects {
    queues: HashMap<PathBuf, mpsc::UnboundedSender<Request>>,
    /// Reads and change notifications use the same counter.
    count: u64,
    changes: HashMap<PathBuf, u64>,
    by_root: HashMap<PathBuf, Project>,
    names: BTreeMap<PathBuf, Name>,
    noticed: HashSet<PathBuf>,
}

#[derive(Default)]
struct Project {
    snapshot: Arc<Snapshot>,
    lua: ProjectLua,
}

/// The run of `project.lua` shared by all names. Losing the last name rolls the unit back.
#[derive(Default)]
pub struct ProjectLua {
    pub source: Option<Arc<str>>,
    pub unit: Option<UnitId>,
}

#[derive(Default)]
struct Name {
    canonical: PathBuf,
    applied: Applied,
}

#[derive(Default)]
struct Applied {
    options: Option<UnitId>,
    accepted: bool,
    changed: Option<Changed>,
    trusted: Option<Arc<UnsafePart>>,
}

impl Projects {
    fn next(&mut self) -> u64 {
        self.count += 1;
        self.count
    }

    fn changed<const N: usize>(&self, roots: [&Path; N]) -> u64 {
        let numbers = roots.iter().filter_map(|root| self.changes.get(*root));
        numbers.max().copied().unwrap_or_default()
    }

    fn current(&self, canonical: &Path) -> Option<&Snapshot> {
        let now = &self.by_root.get(canonical)?.snapshot;
        (now.number >= self.changed([canonical])).then_some(now)
    }

    fn files(&self, root: &Path) -> Option<ProjectFiles> {
        let project = self.by_root.get(&self.names.get(root)?.canonical)?;
        let snapshot = Arc::clone(&project.snapshot);
        let configured = snapshot
            .config
            .as_ref()
            .and_then(|c| c.as_ref().ok()?.name.clone());
        Some(ProjectFiles {
            root: root.to_path_buf(),
            name: configured.unwrap_or_else(|| dir_name(root)),
            snapshot,
        })
    }

    fn names_of(&self, canonical: &Path) -> impl Iterator<Item = &PathBuf> {
        let names = self.names.iter();
        names.filter_map(move |(name, to)| (to.canonical == canonical).then_some(name))
    }

    /// Publish even unchanged reads so older reads cannot supersede them.
    fn publish(&mut self, root: &Path, snapshot: Snapshot) -> (Vec<PathBuf>, Option<UnitId>) {
        let canonical = snapshot.canonical.clone();
        let apply_all = match self.current(&canonical) {
            Some(now) if now.number >= snapshot.number => false,
            current => {
                let changed = current.is_none_or(|now| !now.same_text(&snapshot));
                self.by_root.entry(canonical.clone()).or_default().snapshot = Arc::new(snapshot);
                changed
            }
        };
        let name = self.names.entry(root.to_path_buf()).or_default();
        let before = std::mem::replace(&mut name.canonical, canonical.clone());
        let moved = before != canonical;
        let mut rollback = None;
        if moved && self.by_root.contains_key(&before) && self.names_of(&before).next().is_none() {
            rollback = self.by_root.remove(&before).and_then(|old| old.lua.unit);
            // A slower read under a new name must not bring the forgotten text back.
            let number = self.next();
            self.changes.insert(before, number);
        }
        let mut names = Vec::new();
        if apply_all || moved {
            names.push(root.to_path_buf());
        }
        if apply_all {
            names.extend(self.names_of(&canonical).filter(|name| *name != root).cloned());
        }
        (names, rollback)
    }
}

/// Only an uncached directory can fall back to the nearest known project.
pub fn files_of(ed: &Editor, dir: &Path) -> Option<ProjectFiles> {
    let projects = ed.ext.get::<Projects>()?;
    match cached_root(ed, dir) {
        Some(root) => projects.files(&root?.dir),
        None => {
            let dir = normalize(dir);
            let root = projects
                .names
                .keys()
                .filter(|root| ned_platform::path::below(&dir, root).is_some())
                .max_by_key(|root| root.as_os_str().len())?;
            projects.files(root)
        }
    }
}

/// Start processes with the applied settings. A newly read command may still await trust.
pub fn trusted(ed: &Editor, dir: &Path) -> Option<Arc<UnsafePart>> {
    applied(ed, &files_of(ed, dir)?.root)?.trusted.clone()
}

pub fn environment(ed: &Editor, dir: &Path) -> Vec<(OsString, Option<OsString>)> {
    trusted(ed, dir).map_or_else(Vec::new, |part| part.variables())
}

pub fn files(ed: &Editor, root: &Path) -> Option<ProjectFiles> {
    ed.ext.get::<Projects>()?.files(root)
}

pub fn current_snapshot<'a>(ed: &'a Editor, canonical: &Path) -> Option<&'a Snapshot> {
    ed.ext.get::<Projects>()?.current(canonical)
}

pub fn project_lua<'a>(ed: &'a mut Editor, canonical: &Path) -> Option<&'a mut ProjectLua> {
    Some(&mut ed.ext.get_mut::<Projects>()?.by_root.get_mut(canonical)?.lua)
}

pub fn external_roots(ed: &Editor, root: &Path) -> Vec<PathBuf> {
    if !applies(ed, root) {
        return Vec::new();
    }
    files(ed, root)
        .and_then(|files| Some(files.parsed()?.external_dirs(root)))
        .unwrap_or_default()
}

pub fn known(ed: &Editor) -> Vec<ProjectFiles> {
    ed.ext.get::<Projects>().map_or_else(Vec::new, |projects| {
        projects
            .names
            .keys()
            .filter_map(|root| projects.files(root))
            .collect()
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Off,
    SafeOnly,
    Trusted,
}

pub fn policy(ed: &Editor) -> Policy {
    let value = ed
        .reg
        .options
        .id(PROJECT_SETTINGS.name)
        .map(|id| store::value(ed, id, None, None));
    match value.as_ref().and_then(Value::as_str) {
        Some("off") => Policy::Off,
        Some("safe_only") => Policy::SafeOnly,
        _ => Policy::Trusted,
    }
}

type Then = Box<dyn FnOnce(&mut Cx<'_>, &ProjectFiles, Option<&Rooted>)>;

struct Request {
    command: bool,
    cancel: CancelToken,
    /// Only trust commands need the repository's own programs.
    repositories: Option<Rc<dyn RepositoryPrograms>>,
    then: Then,
}

impl Request {
    fn waits(&self) -> bool {
        !self.cancel.is_cancelled()
    }
}

/// Apply the files and run `then` in the same update. Requests arriving during a read
/// wait for the next one so each caller gets files read after its request.
pub(super) async fn request<T: 'static>(
    core: &AsyncCx,
    root: &Path,
    repositories: Option<Rc<dyn RepositoryPrograms>>,
    then: impl FnOnce(&mut Cx<'_>, &ProjectFiles, Option<&Rooted>) -> T + 'static,
) -> Result<T, CmdError> {
    let invocation = core.invocation();
    let command = invocation.is_some();
    let cancel = invocation.map_or_else(CancelToken::detached, |inv| inv.cancel.child());
    let waiting = CancelOnDrop(cancel.clone());
    let (answer, answered) = oneshot::channel();
    let then = Box::new(
        move |cx: &mut Cx<'_>, files: &ProjectFiles, programs: Option<&Rooted>| {
            let _ = answer.send(then(cx, files, programs));
        },
    );
    let request = Request {
        command,
        cancel,
        repositories,
        then,
    };
    core.update(|cx| enqueue(cx, root, request))?;
    let notice = format!("Reading the project files of {}", ned_platform::path::shown(root));
    // Once `then` ran, its answer counts, whatever happens to the command after that.
    if let Ok(answer) = wait_for(core, Some(("project.load", notice)), answered).await? {
        return Ok(answer);
    }
    waiting.0.check()?;
    Err(CmdError::user("The project's files cannot be read"))
}

fn enqueue(cx: &mut Cx<'_>, root: &Path, request: Request) {
    let queues = &mut cx.editor().ext.get_or_default::<Projects>().queues;
    let request = match queues.get(root) {
        Some(queue) => match queue.send(request) {
            Ok(()) => return,
            Err(mpsc::error::SendError(request)) => request,
        },
        None => request,
    };
    let (queue, requests) = mpsc::unbounded_channel();
    let _ = queue.send(request);
    queues.insert(root.to_path_buf(), queue);
    let root = root.to_path_buf();
    cx.spawn(TaskScope::Detached, "project.load", move |core| {
        Box::pin(answer_requests(core, root, requests))
    });
}

/// The reader runs in its own task so one caller cannot cancel the others' reads.
async fn answer_requests(core: AsyncCx, root: PathBuf, mut queue: mpsc::UnboundedReceiver<Request>) {
    let mut requests = Vec::new();
    loop {
        requests.extend(std::iter::from_fn(|| queue.try_recv().ok()));
        requests.retain(Request::waits);
        if requests.is_empty() {
            return;
        }
        let Ok(number) = core.update(|cx| cx.editor().ext.get_or_default::<Projects>().next()) else {
            return;
        };
        let mut later = Vec::new();
        let read = {
            let repositories = requests.iter().find_map(|r| r.repositories.as_deref());
            let read = pin!(read_files(&core, &root, number, repositories));
            let given_up = pin!(given_up(&requests, &mut queue, &mut later));
            match select(read, given_up).await {
                Either::Left((read, _)) => Some(read),
                Either::Right(_) => None,
            }
        };
        if let Some(read) = read {
            let Ok(unanswered) = core.update(|cx| answer(cx, &root, read, requests)) else {
                return;
            };
            requests = unanswered;
        }
        requests.append(&mut later);
    }
}

/// A new command can supersede a stalled background read. The next read serves both.
async fn given_up(
    requests: &[Request],
    queue: &mut mpsc::UnboundedReceiver<Request>,
    later: &mut Vec<Request>,
) {
    let abandoned = pin!(async {
        for request in requests {
            request.cancel.cancelled().await;
        }
    });
    let overtaken = pin!(async {
        for request in requests.iter().filter(|request| request.command) {
            request.cancel.cancelled().await;
        }
        while let Some(request) = queue.recv().await {
            later.push(request);
            if later.last().is_some_and(|request| request.command) {
                return;
            }
        }
        std::future::pending().await
    });
    select(abandoned, overtaken).await;
}

/// Only a successful read can be stale and need another read.
fn answer(
    cx: &mut Cx<'_>,
    root: &Path,
    read: Result<(Snapshot, Option<Rooted>), String>,
    mut requests: Vec<Request>,
) -> Vec<Request> {
    requests.retain(Request::waits);
    if requests.is_empty() {
        return requests;
    }
    let ed = cx.editor();
    let (snapshot, programs) = match read {
        Ok(read) => read,
        Err(why) => {
            ed.report_error("project.load", &CmdError::user(why));
            // Dropping the requests closes their reply channels and ends every wait.
            return Vec::new();
        }
    };
    let projects = ed.ext.get_or_default::<Projects>();
    if projects.changed([root, &snapshot.canonical]) > snapshot.number {
        return requests;
    }
    let (names, rollback) = projects.publish(root, snapshot);
    if let Some(unit) = rollback {
        crate::unit::rollback(cx, unit);
    }
    for name in names {
        apply(cx, &name);
    }
    if let Some(files) = files(cx.editor(), root) {
        for request in requests {
            if request.waits() {
                (request.then)(cx, &files, programs.as_ref());
            }
        }
    }
    Vec::new()
}

async fn read_files(
    core: &AsyncCx,
    root: &Path,
    number: u64,
    repositories: Option<&dyn RepositoryPrograms>,
) -> Result<(Snapshot, Option<Rooted>), String> {
    let unread = |path: &Path, err: io::Error| format!("{}: {err}", ned_platform::path::shown(path));
    let vfs = &core.services().vfs;
    let canonical = match vfs.canonicalize(root).await {
        Ok(canonical) => canonical,
        Err(err) if err.kind() == io::ErrorKind::Unsupported => root.to_path_buf(),
        // A different spelling of the root would miss its trust pins.
        Err(err) => return Err(unread(root, err)),
    };
    // Read below the canonical root: a link that changes meanwhile cannot lend its trust to other files.
    let text = async |file| {
        let path = canonical.join(file);
        ned_platform::fs::if_present(vfs.read(&path).await)
            .map(|bytes| bytes.map(|b| Arc::<str>::from(String::from_utf8_lossy(&b))))
            .map_err(|err| unread(&path, err))
    };
    let (toml, lua) = try_join(text(CONFIG_FILE), text(LUA_FILE)).await?;
    if toml.is_some() || lua.is_some() {
        trust::stores_ready(core).await;
    }
    let programs = match repositories {
        Some(repos) => trust::programs(core, repos, &canonical).await,
        None => None,
    };
    let snapshot = Snapshot {
        canonical,
        config: toml.as_deref().map(parse),
        toml,
        lua,
        number,
    };
    Ok((snapshot, programs))
}

pub async fn load(core: &AsyncCx, root: &ProjectRoot) -> Result<ProjectFiles, CmdError> {
    request(core, &root.dir, None, |cx, files, _| {
        ask_on_load(cx, files);
        files.clone()
    })
    .await
}

pub(crate) async fn read(core: &AsyncCx, root: &Path) -> Result<ProjectFiles, CmdError> {
    request(core, root, None, |_, files, _| files.clone()).await
}

pub(super) async fn project_here(core: &AsyncCx, inv: &Invocation) -> Result<ProjectRoot, CmdError> {
    let dir = core.read(|r| inv.directory(r.editor()))?;
    let dir = dir
        .filter(|d| ned_platform::fs::ssh::is_absolute(d))
        .ok_or_else(|| CmdError::user("This buffer has no directory"))?;
    find_root(core, &dir)
        .await?
        .ok_or_else(|| CmdError::user(format!("{} is in no project", ned_platform::path::shown(&dir))))
}

/// While a change awaits a read, existing settings may stay or be revoked. No new settings apply.
fn apply(cx: &mut Cx<'_>, root: &Path) {
    let Some(files) = files(cx.editor(), root) else {
        return;
    };
    let current = is_current(cx.editor(), &files);
    let projects = cx.editor().ext.get_or_default::<Projects>();
    let Some(Name { applied: before, .. }) = projects.names.get_mut(root) else {
        return;
    };
    let (accepted, trusted) = (before.accepted, before.trusted.is_some());
    if let Some(unit) = before.options.take() {
        crate::unit::rollback(cx, unit);
    }
    let policy = policy(cx.editor());
    let mut now = Applied::default();
    match &files.snapshot.config {
        Some(Err(err)) => {
            let file = root.join(CONFIG_FILE);
            cx.editor().message(format!(
                "[ned][warning] {}: {err}",
                ned_platform::path::shown(&file)
            ));
        }
        Some(Ok(config)) if policy != Policy::Off => {
            let classified = classify(cx.editor(), config);
            for warning in &classified.warnings {
                let file = root.join(CONFIG_FILE);
                cx.editor().message(format!(
                    "[ned][warning] {}: {warning}",
                    ned_platform::path::shown(&file)
                ));
            }
            let canonical = &files.snapshot.canonical;
            let state = trust::toml_state(cx, canonical, &classified.unsafe_part);
            // Changes preserve safe keys. Task-only changes also preserve trusted programs and options.
            now.changed = trust::toml_changed(cx, canonical, &classified.unsafe_part);
            now.accepted = (state == TrustState::Trusted || now.changed.is_some()) && (current || accepted);
            let unsafe_too = policy == Policy::Trusted
                && (state == TrustState::Trusted || now.changed == Some(Changed::Tasks))
                && (current || trusted);
            let settings = classified
                .safe
                .iter()
                .filter(|_| now.accepted)
                .chain(classified.trusted_only.iter().filter(|_| unsafe_too));
            for setting in settings {
                // Project scopes can also hold writes from init.lua or the session.
                let unit = *now
                    .options
                    .get_or_insert_with(|| cx.editor().units.open_part(CONFIG_FILE.into()));
                set_value(cx, root, setting, unit);
            }
            now.trusted = unsafe_too.then(|| Arc::new(classified.unsafe_part));
        }
        _ => {}
    }
    let projects = cx.editor().ext.get_or_default::<Projects>();
    if let Some(name) = projects.names.get_mut(root) {
        name.applied = now;
    }
    let name = name(cx.editor(), &files);
    cx.editor().projects.rename(root, &name);
    crate::mode::activate::project_loaded(cx, root);
    let arg = Value::Str(Arc::from(ned_platform::path::shown(root).as_ref()));
    cx.emit(EventKind::Feature(Arc::from(LOADED_EVENT)), None, vec![arg]);
}

/// Visits, saves and explicit loads can ask. A disk check alone opens no question.
fn ask_on_load(cx: &mut Cx<'_>, files: &ProjectFiles) {
    if policy(cx.editor()) != Policy::Off && is_current(cx.editor(), files) {
        notice_untrusted(cx, files);
        if let Ready::Asking(asking) = ask::ready(cx, &files.root, &Use::Load) {
            asking.then(cx, |_| {});
        }
    }
}

pub fn reapply(cx: &mut Cx<'_>, canonical: &Path) {
    let projects = cx.editor().ext.get_or_default::<Projects>();
    let names: Vec<PathBuf> = projects.names_of(canonical).cloned().collect();
    for name in names {
        apply(cx, &name);
    }
}

fn set_value(cx: &mut Cx<'_>, root: &Path, setting: &Setting, unit: UnitId) {
    let scope = match setting.mode {
        Some(mode) => OptScope::ProjectMode(root.to_path_buf(), mode),
        None => OptScope::Project(root.to_path_buf()),
    };
    let request = SetRequest {
        option: setting.option,
        scope,
        value: Some(setting.value.clone()),
        source: Source::Project,
    };
    if let Err(err) = store::set_now_for_unit(cx, request, unit) {
        let ed = cx.editor();
        let name = ed
            .reg
            .options
            .name_of(setting.option)
            .map_or_else(String::new, ToString::to_string);
        let file = root.join(CONFIG_FILE);
        ed.message(format!(
            "[ned][warning] {}: `{name}`: {err}",
            ned_platform::path::shown(&file)
        ));
    }
}

fn notice_untrusted(cx: &mut Cx<'_>, files: &ProjectFiles) {
    let waiting: Vec<String> = trust::pending(cx.editor(), files)
        .into_iter()
        .filter(|p| {
            trust::state(cx, &files.snapshot.canonical, p) == TrustState::Untrusted
                && !(p.file == CONFIG_FILE && changed(cx.editor(), &files.root).is_some())
        })
        .flat_map(|p| p.items)
        .collect();
    if waiting.is_empty() {
        return;
    }
    let first = cx
        .editor()
        .ext
        .get_or_default::<Projects>()
        .noticed
        .insert(files.snapshot.canonical.clone());
    if first {
        let name = name(cx.editor(), files);
        cx.editor().message(format!(
            "[ned] {name} has untrusted project settings ({}); \\[project.review_trust]",
            waiting.join(", ")
        ));
    }
}

fn read_project(cx: &mut Cx<'_>, dir: PathBuf) {
    cx.spawn(TaskScope::Detached, "project.load", move |core| {
        Box::pin(async move {
            if let Ok(Some(root)) = find_root(&core, &dir).await {
                let _ = load(&core, &root).await;
            }
        })
    });
}

fn on_created(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first()
        && let Some(buffer) = cx.editor().buffers.get(*b)
        && buffer.kind == BufferKind::File
        && ned_platform::fs::ssh::is_absolute(&buffer.dir)
    {
        let dir = buffer.dir.clone();
        read_project(cx, dir);
    }
    Ok(Value::Nil)
}

fn project_file(ed: &Editor, path: &Path) -> Option<(PathBuf, &'static str)> {
    let mut files = [CONFIG_FILE, LUA_FILE].into_iter();
    let file = files.find(|file| path.ends_with(Path::new(file)))?;
    let dir = path.parent()?.parent()?;
    if !ned_platform::fs::ssh::is_absolute(dir) {
        return None;
    }
    let dir = absolute(ed, dir);
    let root = match ed.projects.lookup(&dir).flatten() {
        Some(root) if super::root::key(&root.dir) == super::root::key(&dir) => root.dir.clone(),
        _ => dir,
    };
    Some((root, file))
}

/// The visited name and the real path can each name a project file, even in different projects.
/// Mark both before starting any read. A single read suffices for all names of one project.
pub(crate) fn file_seen(cx: &mut Cx<'_>, b: BufferId, bytes: Option<u128>, saving: bool) {
    let ed = cx.editor();
    let Some(file) = ed.buffers.get(b).and_then(|buffer| buffer.file.as_ref()) else {
        return;
    };
    let visited = project_file(ed, &file.path);
    let real = file
        .canonical
        .as_deref()
        .filter(|path| *path != file.path)
        .and_then(|path| project_file(ed, path));
    if visited.is_none() && real.is_none() {
        return;
    }
    let projects = ed.ext.get_or_default::<Projects>();
    let number = projects.next();
    let mut reads = Vec::new();
    for (root, file) in visited.iter().chain(&real) {
        let canonical = projects
            .names
            .get(root)
            .map_or(root, |name| &name.canonical)
            .clone();
        let same = projects
            .current(&canonical)
            .is_some_and(|now| now.holds(file, bytes));
        // Even a confirmation rules out an earlier read of different bytes.
        projects.changes.insert(root.clone(), number);
        projects.changes.insert(canonical.clone(), number);
        if same {
            if let Some(project) = projects.by_root.get_mut(&canonical) {
                Arc::make_mut(&mut project.snapshot).number = number;
            }
            continue;
        }
        if reads.iter().any(|(project, _, _)| *project == canonical) {
            continue;
        }
        // Resolving a directory link does not open a second name for the same project.
        let name = if visited.as_ref().is_some_and(|(dir, _)| dir == root) {
            root
        } else if let Some(name) = projects.names_of(&canonical).next() {
            name
        } else if visited.is_none() {
            root
        } else {
            continue;
        };
        reads.push((canonical, name.clone(), projects.names.contains_key(name)));
    }
    for (_, name, known) in reads {
        if saving && visited.as_ref().is_some_and(|(dir, _)| *dir == name) {
            read_project(cx, name);
            continue;
        }
        cx.spawn(TaskScope::Detached, "project.load", move |core| {
            Box::pin(async move {
                // A file reached through a link can be outside every project.
                if known || matches!(find_root(&core, &name).await, Ok(Some(root)) if root.dir == name) {
                    let _ = read(&core, &name).await;
                }
            })
        });
    }
}

fn subscription(
    unit: ned_base::UnitId,
    kind: EventKind,
    callback: fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
) -> Subscription {
    Subscription {
        id: SubId::default(),
        kind,
        priority: 0,
        scope: Scope::Global,
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(callback)),
        owner: unit,
    }
}

pub fn reapply_all(cx: &mut Cx<'_>) {
    let projects = cx.editor().ext.get_or_default::<Projects>();
    let names: Vec<PathBuf> = projects.names.keys().cloned().collect();
    for name in names {
        apply(cx, &name);
        if let Some(files) = files(cx.editor(), &name) {
            ask_on_load(cx, &files);
        }
    }
}

fn on_policy(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Map(scope)) = args.get(1)
        && scope.get("scope").and_then(Value::as_str) == Some("global")
    {
        reapply_all(cx);
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let unit = reg.unit();
    reg.on(subscription(unit, EventKind::BufferCreated, on_created));
    if let Some(id) = reg.editor().reg.options.id(PROJECT_SETTINGS.name) {
        reg.on(subscription(unit, EventKind::OptionChanged(id), on_policy));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
format = 1
name = "model-engine"

[options]
"whitespace.trim_on_save" = true

[mode.cpp.options]
"lsp.format_on_save" = true

[[tasks]]
name = "build"
cmd = "cmake --build build -j14"
dir = "."

[[tasks]]
name = "test"
cmd = "ctest --test-dir build --output-on-failure"

[lsp.cpp]
cmd = ["clangd", "--header-insertion=never"]

[formatter.cpp]
cmd = ["clang-format", "--assume-filename={path}"]

[env]
CMAKE_BUILD_PARALLEL_LEVEL = "14"

[surprise]
x = 1
"#;

    #[test]
    fn a_project_cannot_set_its_own_policy() {
        let t = crate::server::tests::TestCore::new();
        let config = parse("[options]\n\"project.settings\" = \"off\"").unwrap();
        let classified = t.read(|ed| classify(ed, &config));
        assert!(classified.safe.is_empty() && classified.trusted_only.is_empty());
        assert!(
            classified
                .warnings
                .iter()
                .any(|w| w.contains(PROJECT_SETTINGS.name))
        );
    }

    #[test]
    fn newer_formats_and_bad_toml_are_refused() {
        assert!(parse("format = 2").is_err());
        assert!(parse("name = ").is_err());
    }

    #[test]
    fn an_invalid_path_is_not_a_missing_project_file() {
        let t = crate::server::tests::TestCore::new();
        let read = read_files(&t.core, Path::new("bad\0name"), 1, None);
        assert!(tokio::task::LocalSet::new().block_on(&t.rt, read).is_err());
    }

    #[test]
    fn a_reader_that_panics_leaves_no_dead_queue() {
        let t = crate::server::tests::TestCore::new();
        let root = Path::new("/");
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let failed = request(&t.core, root, None, |_, _, _| panic!("planted")).await;
            assert!(matches!(failed, Err(CmdError::User(_))));
            let read = read(&t.core, root).await;
            assert_eq!(read.expect("a new reader").root, root);
        });
    }

    #[test]
    fn the_pin_follows_what_runs_only() {
        let config = parse(EXAMPLE).expect("parses");
        let digest = |text: &str| parse(text).expect("parses").programs.digest();
        let changed = |from: &str, to: &str| digest(&EXAMPLE.replace(from, to)) != config.programs.digest();
        assert!(
            changed("ctest --test-dir", "ctest -j4 --test-dir"),
            "a task's command"
        );
        assert!(changed("dir = \".\"", "dir = \"..\""), "where a task runs");
        assert!(
            changed("--header-insertion=never", "--header-insertion=iwyu"),
            "an argv"
        );
        assert!(!changed("model-engine", "engine"), "the name is safe");
        assert!(
            !changed("name = \"test\"", "name = \"check\""),
            "so is a task's name"
        );
        assert_eq!(config.programs.digest().len(), 64);
        let no_tasks = parse("[env]\nA = \"1\"\n").expect("parses").programs;
        assert!(
            !no_tasks.canonical().contains("tasks"),
            "no tasks, no key: a pin made before tasks were pinned still holds"
        );
    }

    #[test]
    fn the_pin_sorts_the_keys_of_an_entry_built_in_another_order() {
        let mut part = UnsafePart::default();
        part.lsp.insert(
            "rust".to_owned(),
            serde_json::json!({ "cmd": "ra", "args": { "z": 1, "a": 2 } }),
        );
        assert!(
            part.canonical().contains(r#"{"args":{"a":2,"z":1},"cmd":"ra"}"#),
            "{}",
            part.canonical()
        );
    }

    #[test]
    fn the_programs_are_pinned_with_the_rest_of_the_unsafe_part() {
        use crate::project::trust::{decide, decision, toml_part};
        use ned_store::StoreService;
        use ned_store::schema::trust::Decision;
        let store = StoreService::in_memory();
        let root = Path::new("/p");
        let state = |part: &UnsafePart| {
            let p = toml_part(part, Arc::from(EXAMPLE));
            decision(&store, root, p.file, &p.sha256)
        };
        let part = parse(EXAMPLE).expect("parses").programs;
        assert_eq!(state(&part), TrustState::Untrusted, "undecided");
        let pending = toml_part(&part, Arc::from(EXAMPLE));
        decide(&store, root, std::slice::from_ref(&pending), Decision::Trusted, 1);
        assert_eq!(state(&part), TrustState::Trusted);
        let changed = parse(&EXAMPLE.replace("--header-insertion=never", "--header-insertion=iwyu"))
            .expect("parses")
            .programs;
        assert_eq!(
            state(&changed),
            TrustState::Untrusted,
            "another argv is undecided again"
        );
        decide(&store, root, &[pending], Decision::Denied, 2);
        assert_eq!(state(&part), TrustState::Denied);
    }

    #[test]
    fn external_roots_are_directories_and_safe() {
        let text = "external_roots = [\"/usr/include\", \"~/src/raylib\", \"../vendor/./lib\"]";
        let config = parse(text).expect("parses");
        let home = PathBuf::from(std::env::var_os("HOME").expect("a home"));
        assert_eq!(
            config.external_dirs(Path::new("/p/app")),
            [
                PathBuf::from("/usr/include"),
                home.join("src/raylib"),
                PathBuf::from("/p/vendor/lib")
            ],
            "`~` is the home directory, a relative one is under the root"
        );
        assert!(config.programs.is_empty(), "nothing that runs");
        let bad = parse("external_roots = [\"/a\", 1]").expect("parses");
        assert_eq!(bad.external_dirs(Path::new("/p")), [PathBuf::from("/a")]);
        assert_eq!(
            bad.warnings,
            ["`external_roots` holds a value that is not a directory's name"]
        );
        let not_a_list = parse("external_roots = \"/a\"").expect("parses");
        assert_eq!(
            not_a_list.warnings,
            ["`external_roots` is not a list of directories"]
        );
    }
}
