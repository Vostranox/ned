// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Load units own registrations made by Lua code and its deferred callbacks.
//! Failure or timeout rolls back the unit. Reloading the configuration rolls back
//! its units in reverse load order.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::future::{Future, poll_fn};
use std::hash::Hash;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use mlua::chunk::ChunkMode;
use mlua::{Lua, MultiValue, Table};
use ned_base::trace::panic_message;
use ned_base::{CancelToken, ErrorKind, InterruptReason, OptionId, Prio, UnitId};
use ned_core::command::Args;
use ned_core::command::kbd_macro::MACROS_FILE;
use ned_core::editor::{Editor, StartupInfo};
use ned_core::event::EventKind;
use ned_core::event::bus::{Scope, SubOptions, Subscription, subscribe_with};
use ned_core::face::{self, spec::FaceDesc, spec::FaceEntry};
use ned_core::files::visit::abbreviate;
use ned_core::help::{DeferredSettings, PackageSettings, SettingsBaseline};
use ned_core::keymap::places::{self, Wanted};
use ned_core::keymap::source::{self, SCHEME_SAVED, SchemeInForce};
pub use ned_core::keymap::source::{SCHEME_WRITTEN, SCHEMES_DIR, is_scheme_name};
use ned_core::lua_syntax::string_literal;
use ned_core::option::store::{self as options, SetRequest};
use ned_core::option::{OptScope, OptType, OptionError, Rollback, Source};
use ned_core::registry::{KEY_FILE_UNIT, OwnerClass, RegisterError, Registrar};
use ned_core::unit::{PackageId, PackageUnits};
use ned_core::value::{Callback, ScriptError, SourceLoc, Value};
use ned_core::view::frame::{self, EARLY_CACHE_FILE, EarlyCache, EarlyStart};
use ned_core::{AsyncCx, CmdError, CmdFlags, CmdResult, CommandDef, Cx, Handler, Invocation};
use ned_platform::dirs::Dirs;
use ned_platform::fs::Bytes;
use ned_store::settings_toml::{Setting, SettingsError, SettingsFile};
use slotmap::{DefaultKey, SlotMap};

use crate::api::modal::Registration;
use crate::vm::{Shared, Vm};
use crate::{embed, error, interrupt, require, sampler};

pub const STARTUP_FILES: [&str; 3] = {
    let [init, local] = ned_store::config::LUA_FILES;
    [init, local, MACROS_FILE]
};

pub const SETTINGS_FILE: &str = "settings.toml";

pub const THEMES_DIR: &str = "themes";

pub const UNIT_TIMEOUT: Duration = Duration::from_secs(2);

pub const RELOAD_COMMAND: &str = "settings.reload";

pub const EVAL_UNIT: &str = "[eval]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitOptions {
    pub timeout: Option<Duration>,
    /// Whether it is a startup unit, allowing blocking reads by `io` and `require`.
    pub startup: bool,
    pub class: OwnerClass,
}

impl UnitOptions {
    pub fn startup() -> Self {
        Self {
            timeout: Some(UNIT_TIMEOUT),
            startup: true,
            class: OwnerClass::User,
        }
    }

    fn scheme() -> Self {
        Self {
            class: OwnerClass::Scheme,
            ..Self::startup()
        }
    }

    pub fn reload() -> Self {
        Self {
            startup: false,
            ..Self::startup()
        }
    }

    /// Evaluations have no deadline but remain interruptible.
    pub fn evaluation() -> Self {
        Self {
            timeout: None,
            startup: false,
            class: OwnerClass::User,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Registered {
    pub commands: u32,
    pub bindings: u32,
    pub hooks: u32,
    pub tasks: u32,
}

impl fmt::Display for Registered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = [
            (self.commands, "command"),
            (self.bindings, "binding"),
            (self.hooks, "hook"),
            (self.tasks, "task"),
        ]
        .into_iter()
        .filter(|&(n, _)| n > 0)
        .map(|(n, what)| format!("{n} {what}{}", if n == 1 { "" } else { "s" }))
        .collect();
        if parts.is_empty() {
            f.write_str("nothing")
        } else {
            f.write_str(&parts.join(", "))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnitOutcome {
    Ok,
    Failed {
        message: Arc<str>,
        traceback: Option<Arc<str>>,
    },
    TimedOut {
        after: Duration,
    },
    /// The user interrupted it with this binding.
    Interrupted(String),
}

impl UnitOutcome {
    /// The status that machine-readable reports give it (`--check-config --json`, the startup marker).
    pub fn status(&self) -> UnitStatus {
        match self {
            UnitOutcome::Ok => UnitStatus::Ok,
            UnitOutcome::Failed { .. } => UnitStatus::Error,
            UnitOutcome::TimedOut { .. } => UnitStatus::Timeout,
            UnitOutcome::Interrupted(_) => UnitStatus::Interrupted,
        }
    }

    pub fn error(&self) -> Option<String> {
        match self {
            UnitOutcome::Ok => None,
            UnitOutcome::Failed { message, .. } => Some(message.to_string()),
            UnitOutcome::TimedOut { after } => Some(format!("interrupted after {} ms", after.as_millis())),
            UnitOutcome::Interrupted(key) => Some(ScriptError::Interrupted(key.clone()).to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitStatus {
    Ok,
    Error,
    Timeout,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitReport {
    pub name: Arc<str>,
    pub outcome: UnitOutcome,
    pub elapsed: Duration,
    pub rolled_back: Registered,
    /// How much of `elapsed` went to blocking file reads.
    pub io: Duration,
    pub diagnostics: Vec<Diagnostic>,
}

impl UnitReport {
    pub fn ok(&self) -> bool {
        self.outcome == UnitOutcome::Ok
    }

    pub fn millis(&self) -> f64 {
        tenths(self.elapsed)
    }

    pub fn io_millis(&self) -> f64 {
        tenths(self.io)
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = self.outcome_lines();
        lines.extend(self.diagnostics.iter().map(Diagnostic::line));
        lines
    }

    fn outcome_lines(&self) -> Vec<String> {
        let name = &self.name;
        match &self.outcome {
            UnitOutcome::Ok if self.io_millis() > 0.0 => vec![format!(
                "[ned][ok] {name} {:.1} ms ({:.1} ms reading files)",
                self.millis(),
                self.io_millis()
            )],
            UnitOutcome::Ok => vec![format!("[ned][ok] {name} {:.1} ms", self.millis())],
            UnitOutcome::Failed { message, traceback } => {
                let mut lines = vec![format!("[ned][error] {message}")];
                if let Some(traceback) = traceback {
                    lines.extend(traceback.lines().map(|line| format!("  {}", line.trim_start())));
                }
                lines.push(format!("  rolled back: {}", self.rolled_back));
                lines
            }
            UnitOutcome::TimedOut { after } => vec![format!(
                "[ned][error] {name}: interrupted after {} ms; rolled back: {}",
                after.as_millis(),
                self.rolled_back
            )],
            UnitOutcome::Interrupted(key) => vec![format!(
                "[ned][error] {name}: {}; rolled back: {}",
                ScriptError::Interrupted(key.clone()),
                self.rolled_back
            )],
        }
    }

    fn failed(name: &str, message: String, elapsed: Duration) -> UnitReport {
        UnitReport {
            name: Arc::from(name),
            outcome: UnitOutcome::Failed {
                message: Arc::from(message),
                traceback: None,
            },
            elapsed,
            rolled_back: Registered::default(),
            io: Duration::ZERO,
            diagnostics: Vec::new(),
        }
    }
}

fn tenths(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e4).round() / 10.0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLevel {
    /// Skipped, the rest applied (an unknown option in `settings.toml`).
    Warning,
    /// Not applied at all.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub level: DiagnosticLevel,
    pub place: Arc<str>,
    pub message: Arc<str>,
}

impl Diagnostic {
    fn warning(place: impl Into<Arc<str>>, message: impl Into<Arc<str>>) -> Self {
        Diagnostic {
            level: DiagnosticLevel::Warning,
            place: place.into(),
            message: message.into(),
        }
    }

    pub fn line(&self) -> String {
        let tag = match self.level {
            DiagnosticLevel::Warning => "warning",
            DiagnosticLevel::Error => "error",
        };
        format!("[ned][{tag}] {}: {}", self.place, self.message)
    }
}

#[derive(Debug, Default)]
pub(crate) struct UnitState {
    running: Cell<Option<(UnitId, OwnerClass)>>,
    adopted: Cell<Option<(UnitId, OwnerClass)>>,
    children: RefCell<HashMap<UnitId, SlotMap<DefaultKey, CancelToken>>>,
    /// The unit of registrations made outside load units (commands defining commands); never rolled back.
    own: Cell<Option<UnitId>>,
    startup: Cell<bool>,
    registered: Cell<Registered>,
    io: Cell<Duration>,
    config: RefCell<Vec<UnitId>>,
    /// Only `--check-config` collects the units run by the scheme watcher and package loaders.
    checked_units: RefCell<Option<Vec<UnitReport>>>,
    /// Recognize startup files visited through symlink targets too.
    config_real: RefCell<Option<PathBuf>>,
    evaluated: RefCell<HashMap<Arc<str>, UnitId>>,
    /// An evaluation's chunk runs: its commands may replace the user's own ([`UnitState::user_unit`]).
    evaluating: Cell<bool>,
    reloading: RefCell<Option<ReloadAppliers>>,
}

#[derive(Clone, Copy, Debug)]
struct Saved {
    running: Option<(UnitId, OwnerClass)>,
    adopted: Option<(UnitId, OwnerClass)>,
    startup: bool,
    registered: Registered,
    io: Duration,
}

impl UnitState {
    pub(crate) fn owner(&self, ed: &mut Editor) -> (UnitId, OwnerClass) {
        if let Some(running) = self.running.get() {
            return running;
        }
        if let Some(adopted) = self.adopted.get().filter(|(unit, _)| ed.units.is_open(*unit)) {
            return adopted;
        }
        let own = match self.own.get().filter(|&unit| ed.units.get(unit).is_some()) {
            Some(unit) => unit,
            None => {
                let unit = ed.units.open("lua");
                self.own.set(Some(unit));
                unit
            }
        };
        (own, OwnerClass::User)
    }

    pub(crate) fn evaluating(&self) -> bool {
        self.evaluating.get()
    }

    /// Evaluations may replace user commands but must leave base, scheme and package commands alone.
    pub(crate) fn user_unit(&self, unit: UnitId) -> bool {
        self.config.borrow().contains(&unit)
            || self.evaluated.borrow().values().any(|&u| u == unit)
            || self.own.get() == Some(unit)
    }

    pub(crate) fn running(&self) -> Option<UnitId> {
        self.running.get().map(|(unit, _)| unit)
    }

    /// Stores and child callbacks follow the innermost unit or callback.
    pub(crate) fn adoption(&self) -> Option<(UnitId, OwnerClass)> {
        self.adopted.get()
    }

    /// A running load unit still owns registrations for rollback.
    pub(crate) fn recording(&self) -> Option<UnitId> {
        self.running.get().or(self.adoption()).map(|(unit, _)| unit)
    }

    pub(crate) fn adopt(&self, unit: Option<(UnitId, OwnerClass)>) -> Adopting<'_> {
        Adopting {
            units: self,
            previous: self.adopted.replace(unit),
        }
    }

    pub(crate) fn count(&self, add: impl FnOnce(&mut Registered)) {
        let mut registered = self.registered.get();
        add(&mut registered);
        self.registered.set(registered);
    }

    pub(crate) fn startup(&self) -> bool {
        self.startup.get()
    }

    pub(crate) fn can_read_module(&self) -> bool {
        self.startup() || (self.running().is_some() && self.reloading.borrow().is_some())
    }

    pub(crate) fn phase(&self) -> &'static str {
        if self.startup.get() { "init" } else { "running" }
    }

    pub(crate) fn account_io(&self, took: Duration) {
        self.io.set(self.io.get().saturating_add(took));
    }

    fn begin(&self, unit: UnitId, class: OwnerClass, startup: bool) -> Saved {
        Saved {
            running: self.running.replace(Some((unit, class))),
            adopted: self.adopted.replace(Some((unit, class))),
            startup: self.startup.replace(startup),
            registered: self.registered.take(),
            io: self.io.take(),
        }
    }

    fn end(&self, saved: Saved) -> (Registered, Duration) {
        self.running.set(saved.running);
        self.adopted.set(saved.adopted);
        self.startup.set(saved.startup);
        (
            self.registered.replace(saved.registered),
            self.io.replace(saved.io),
        )
    }
}

/// The runner owns this registration, so a retained Lua handle keeps only its result.
pub(crate) struct Child {
    shared: Rc<Shared>,
    unit: UnitId,
    key: DefaultKey,
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(live) = self.shared.units.children.borrow_mut().get_mut(&self.unit) {
            live.remove(self.key);
        }
    }
}

/// Record one rollback per unit, even for a timer that starts a task on every tick.
pub(crate) fn track_child(
    lua: &Lua,
    shared: &Rc<Shared>,
    cancel: &CancelToken,
) -> mlua::Result<Option<Child>> {
    let Some(unit) = shared.units.recording() else {
        return Ok(None);
    };
    let children = &shared.units.children;
    if !children.borrow().contains_key(&unit) {
        let owner = Rc::downgrade(shared);
        crate::api::update(lua, |cx, _| {
            if !cx.editor().units.is_open(unit) {
                return Err(error::cancelled());
            }
            cx.editor().units.record(
                unit,
                Box::new(move |cx| {
                    if let Some(shared) = owner.upgrade()
                        && let Some(live) = shared.units.children.borrow_mut().remove(&unit)
                    {
                        for token in live.values() {
                            token.cancel();
                        }
                    }
                    cx.services().jobs.kill_owned_by(&ned_proc::Owner::Unit(unit));
                }),
            );
            Ok(())
        })??;
    }
    let key = children
        .borrow_mut()
        .entry(unit)
        .or_default()
        .insert(cancel.clone());
    shared.units.count(|r| r.tasks += 1);
    Ok(Some(Child {
        shared: Rc::clone(shared),
        unit,
        key,
    }))
}

/// Adopt the unit for each poll only, so unrelated tasks cannot register under it
/// while this future is suspended.
pub(crate) fn adopted<F: Future + 'static>(
    shared: Rc<Shared>,
    unit: Option<(UnitId, OwnerClass)>,
    fut: F,
) -> impl Future<Output = F::Output> + 'static {
    let mut fut = Box::pin(fut);
    poll_fn(move |cx| {
        let _adopting = shared.units.adopt(unit);
        fut.as_mut().poll(cx)
    })
}

pub(crate) struct Adopting<'a> {
    units: &'a UnitState,
    previous: Option<(UnitId, OwnerClass)>,
}

impl Drop for Adopting<'_> {
    fn drop(&mut self) {
        self.units.adopted.set(self.previous);
    }
}

struct Raised<'a>(&'a Cell<bool>, bool);

impl<'a> Raised<'a> {
    fn raise(flag: &'a Cell<bool>) -> Self {
        Raised(flag, flag.replace(true))
    }
}

impl Drop for Raised<'_> {
    fn drop(&mut self) {
        // A nested run must leave the outer flag raised.
        self.0.set(self.1);
    }
}

/// Each change remembers the value it replaced. Removing a shadowed change passes
/// that value on to its successor, so units can unload in any order.
pub struct SlotOwners<K, V>(RefCell<HashMap<K, Vec<(UnitId, V)>>>);

impl<K, V> Default for SlotOwners<K, V> {
    fn default() -> Self {
        Self(RefCell::new(HashMap::new()))
    }
}

impl<K: Eq + Hash, V> SlotOwners<K, V> {
    pub fn record(&self, key: K, unit: UnitId, previous: V) {
        self.0.borrow_mut().entry(key).or_default().push((unit, previous));
    }

    pub(crate) fn holds(&self, key: &K, unit: UnitId) -> bool {
        self.0
            .borrow()
            .get(key)
            .and_then(|changes| changes.last())
            .is_some_and(|(owner, _)| *owner == unit)
    }

    pub fn forget(&self, key: &K) {
        self.0.borrow_mut().remove(key);
    }

    /// Undoes the unit's latest write and returns the value to restore if that write still holds the slot.
    pub fn restore(&self, key: &K, unit: UnitId) -> Option<V> {
        let mut slots = self.0.borrow_mut();
        let changes = slots.get_mut(key)?;
        let i = changes.iter().rposition(|(owner, _)| *owner == unit)?;
        let (_, previous) = changes.remove(i);
        if let Some(next) = changes.get_mut(i) {
            next.1 = previous;
            return None;
        }
        if changes.is_empty() {
            slots.remove(key);
        }
        Some(previous)
    }
}

struct Ran {
    report: UnitReport,
    failure: Option<ErrorKind>,
    unit: Option<UnitId>,
    values: MultiValue,
}

/// Lua strings can contain arbitrary bytes. Successful user units named after startup
/// files participate in `settings.reload`. If Rust panics, roll back and report the
/// unit before resuming the panic.
pub fn run_source(core: &AsyncCx, name: &str, source: &[u8], opts: &UnitOptions) -> UnitReport {
    run_source_unit(core, name, source, opts).0
}

/// Returns the unit ID only if the unit is still open after execution.
pub fn run_source_unit(
    core: &AsyncCx,
    name: &str,
    source: &[u8],
    opts: &UnitOptions,
) -> (UnitReport, Option<UnitId>) {
    let ran = run_unit(core, name, Code::Text(source), opts, None);
    if let (Some(unit), Some(vm)) = (ran.unit, Vm::of(core))
        && ran.report.ok()
        && opts.class == OwnerClass::User
        && STARTUP_FILES.contains(&name)
    {
        vm.shared().units.config.borrow_mut().push(unit);
    }
    (report(core, ran.report, opts.startup), ran.unit)
}

pub fn run_embedded(core: &AsyncCx, name: &str, path: &'static str, opts: &UnitOptions) -> UnitReport {
    report(
        core,
        run_unit(core, name, Code::Embedded(path), opts, None).report,
        opts.startup,
    )
}

#[derive(Clone, Copy)]
enum Code<'a> {
    Text(&'a [u8]),
    Embedded(&'static str),
}

pub(crate) fn package_name(ed: &Editor, unit: UnitId) -> Option<String> {
    Some(ed.ext.get::<PackageUnits>()?.0.get(&unit)?.name.clone())
}

fn checked_package(core: &AsyncCx, report: impl FnOnce() -> UnitReport) {
    if let Some(vm) = Vm::of(core)
        && let Some(checked) = vm.shared().units.checked_units.borrow_mut().as_mut()
    {
        checked.push(report());
    }
}

/// A refusal before the entry point runs has no Lua unit to report it.
pub(crate) fn package_refused(core: &AsyncCx, name: &str, path: &Path, why: &str) {
    checked_package(core, || {
        let path = crate::api::path_string(path);
        let prefix = format!("{}: ", crate::plugin::manifest::FILE);
        let why = why.strip_prefix(&prefix).unwrap_or(why);
        UnitReport::failed(name, format!("{name}: {path}: {why}"), Duration::ZERO)
    });
}

pub(crate) fn run_package(
    core: &AsyncCx,
    name: &str,
    package: PackageId,
    source: &str,
) -> (UnitReport, Option<UnitId>) {
    let ran = run_unit(
        core,
        name,
        Code::Text(source.as_bytes()),
        &UnitOptions::reload(),
        Some(package),
    );
    let report = report(core, ran.report, false);
    checked_package(core, || report.clone());
    if let Some(unit) = ran.unit {
        let _ = core.update(|cx| {
            if let Some(&PackageSettings(apply)) = cx.editor().ext.get::<PackageSettings>() {
                apply(cx, unit);
            }
        });
    }
    // Flush edits from the package before marking its bindings ready.
    let _ = core.read(|_| ());
    (report, ran.unit)
}

/// The caller reports the result unless a panic forces us to report before unwinding.
fn run_unit(core: &AsyncCx, name: &str, code: Code<'_>, opts: &UnitOptions, owner: Option<PackageId>) -> Ran {
    let started = Instant::now();
    let failed = |message: String| Ran {
        report: UnitReport::failed(name, format!("{name}: {message}"), started.elapsed()),
        failure: None,
        unit: None,
        values: MultiValue::new(),
    };
    let Some(vm) = Vm::of(core) else {
        return failed("no Lua VM".to_owned());
    };
    let unit = match core.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open(name);
        if let Some(package) = owner {
            ed.ext
                .get_or_default::<PackageUnits>()
                .0
                .insert(unit, Arc::new(package));
            ed.units.record(
                unit,
                Box::new(move |cx| {
                    cx.editor().ext.get_or_default::<PackageUnits>().0.remove(&unit);
                }),
            );
        }
        unit
    }) {
        Ok(unit) => unit,
        Err(err) => return failed(err.to_string()),
    };
    let units = &vm.shared().units;
    let saved = units.begin(unit, opts.class, opts.startup);
    // mlua resumes a panic of a `ned.*` function where the chunk was called; catching it here ends the
    // unit in every case, so a unit that died never owns later registrations or keeps startup-only I/O.
    let ran = panic::catch_unwind(AssertUnwindSafe(|| run_chunk(core, &vm, name, code, opts)));
    let (registered, io) = units.end(saved);
    let (result, fired) = match ran {
        Ok(ran) => ran,
        Err(panicked) => {
            rollback(core, unit);
            let died = UnitReport {
                rolled_back: registered,
                io,
                ..UnitReport::failed(
                    name,
                    format!("{name}: internal error: {}", panic_message(&*panicked)),
                    started.elapsed(),
                )
            };
            report(core, died, opts.startup);
            panic::resume_unwind(panicked);
        }
    };
    let failure = result.as_ref().err().map(error::kind_of);
    let (outcome, values) = match result {
        Ok(values) => (UnitOutcome::Ok, values),
        Err(err) => (outcome_of(core, &err, fired, name, opts), MultiValue::new()),
    };
    let ok = outcome == UnitOutcome::Ok;
    let rolled_back = if ok {
        if !opts.startup && registered.commands > 0 {
            finish_command_settings(core, &mut []);
        }
        Registered::default()
    } else {
        rollback(core, unit);
        registered
    };
    let diagnostics = if ok && opts.class != OwnerClass::Base {
        core.update(|cx| {
            let ed = cx.editor();
            if registered.bindings > 0 || places::has_mentions(ed, unit) {
                keymap_warnings(ed, unit, opts.class)
            } else {
                Vec::new()
            }
        })
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ran {
        report: UnitReport {
            name: Arc::from(name),
            outcome,
            elapsed: started.elapsed(),
            rolled_back,
            io,
            diagnostics,
        },
        failure,
        unit: ok.then_some(unit),
        values,
    }
}

/// Startup files, their scheme and the two package loaders may all define maps
/// for one another. Pending checks track the owners so rollback and rebinding still take effect.
#[derive(Default)]
struct PendingKeymaps {
    loads: usize,
    waiting: Vec<Waiting>,
    units: Vec<(UnitId, OwnerClass)>,
    checker: Option<Waker>,
    unreadable: Option<String>,
}

type Install = Box<dyn FnOnce(&Lua) -> mlua::Result<()>>;

struct Waiting {
    unit: UnitId,
    class: OwnerClass,
    names: Vec<(Wanted, String)>,
    at: Arc<str>,
    install: Install,
}

/// Keep declarations needing concrete IDs out of the registry until their names resolve.
/// The usual end-of-load check reports anything still missing at the original call site.
pub(crate) fn after_names(
    lua: &Lua,
    names: Vec<(Wanted, String)>,
    at: Option<Arc<str>>,
    install: impl FnOnce(&Lua) -> mlua::Result<Registration> + 'static,
) -> mlua::Result<Registration> {
    if names.is_empty()
        || crate::api::update(lua, |cx, _| {
            names.iter().all(|(kind, name)| kind.exists(cx.editor(), name))
        })?
    {
        return install(lua);
    }
    let at = at.map_or_else(|| crate::api::keymap::written_at(lua), Ok)?;
    let handle = Registration::new(|_| {});
    let pending = handle.clone();
    let shared = Shared::of(lua)?;
    crate::module::note_names(lua, |ed, unit| {
        for (kind, name) in &names {
            places::mention(ed, unit, *kind, name, Arc::clone(&at));
        }
        let (_, class) = shared.units.owner(ed);
        let pending_maps = ed.ext.get_or_default::<PendingKeymaps>();
        let first = !pending_maps.waiting.iter().any(|row| row.unit == unit);
        pending_maps.waiting.push(Waiting {
            unit,
            class,
            names,
            at,
            install: Box::new(move |lua| pending.complete(|| install(lua))),
        });
        if first {
            let forget = move |cx: &mut Cx<'_>| {
                let pending = cx.editor().ext.get_or_default::<PendingKeymaps>();
                pending.waiting.retain(|row| row.unit != unit);
            };
            ed.units.record(unit, Box::new(forget));
        }
    })?;
    Ok(handle)
}

pub(crate) fn resolve_names(lua: &Lua) -> mlua::Result<()> {
    let shared = Shared::of(lua)?;
    let units = &shared.units;
    let core = shared.core()?;
    // A parent mode may itself have been waiting for its parent.
    while let Ok(Some(row)) = core.update(|cx| {
        let ed = cx.editor();
        let waiting = &ed.ext.get::<PendingKeymaps>()?.waiting;
        let i = waiting
            .iter()
            .position(|row| row.names.iter().all(|(kind, name)| kind.exists(ed, name)))?;
        Some(ed.ext.get_mut::<PendingKeymaps>()?.waiting.remove(i))
    }) {
        let saved = units.begin(row.unit, row.class, units.startup());
        let result = (row.install)(lua);
        units.end(saved);
        if let Err(err) = result {
            let _ = core.update(|cx| {
                report_diagnostics(cx.editor(), &[Diagnostic::warning(row.at, err.to_string())])
            });
        }
    }
    Ok(())
}

/// Pair each deferral with `finish_keymap_checks`. Only the last loader sees all the maps.
pub fn defer_keymap_checks(ed: &mut Editor) {
    ed.ext.get_or_default::<PendingKeymaps>().loads += 1;
}

async fn settle_options(core: &AsyncCx) {
    if core.activity().events_queued {
        core.idle().await;
    }
}

/// Deliver settings changes before the initial scheme starts watching for later changes.
pub async fn begin_config_check(core: &AsyncCx) {
    settle_options(core).await;
    if let Some(vm) = Vm::of(core) {
        vm.shared().units.checked_units.replace(Some(Vec::new()));
    }
}

/// The command-line checker needs package diagnostics before it exits. The interactive
/// editor lets the loaders finish in the background without holding up the first frame.
pub async fn finish_config_check(core: &AsyncCx, reports: &mut Vec<UnitReport>) {
    poll_fn(|task| {
        core.update(|cx| {
            let pending = cx.editor().ext.get_or_default::<PendingKeymaps>();
            if pending.loads > 1 {
                pending.checker = Some(task.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .unwrap_or(Poll::Ready(()))
    })
    .await;
    settle_options(core).await;
    crate::pkg::report_failed_dependencies(core);
    if let Some(vm) = Vm::of(core)
        && let Some(checked) = vm.shared().units.checked_units.take()
    {
        reports.extend(checked);
    }
    finish_startup_reports(core, reports);
}

/// Lets any layout change requested by the files take effect before checking their bindings.
pub async fn finish_startup_keymaps(core: &AsyncCx, reports: &mut [UnitReport]) {
    settle_options(core).await;
    finish_startup_reports(core, reports);
}

fn finish_startup_reports(core: &AsyncCx, reports: &mut [UnitReport]) {
    let _ = core.update(|cx| {
        let ed = cx.editor();
        if let Some(name) = ed
            .ext
            .get_mut::<PendingKeymaps>()
            .and_then(|p| p.unreadable.take())
        {
            finish_scheme_read(ed, &name, reports);
        }
        finish_keymap_checks(ed, reports);
    });
}

pub(crate) fn finish_keymap_checks(ed: &mut Editor, reports: &mut [UnitReport]) {
    let pending = ed.ext.get_or_default::<PendingKeymaps>();
    pending.loads -= 1;
    if pending.loads > 0 {
        if let Some(checker) = pending.checker.take() {
            checker.wake();
        }
        return;
    }
    let units = std::mem::take(&mut pending.units);
    let mut unknown = source::unknown_keymaps_in(ed, &units);
    for (unit, class) in units {
        if let Some(owner) = ed.units.get(unit) {
            let report = reports.iter_mut().find(|r| r.ok() && r.name == owner.name);
            let maps = unknown.remove(&(unit, class)).unwrap_or_default();
            let mut diagnostics = name_warnings(ed, unit, maps);
            diagnostics.extend(unknown_commands(ed, unit, class));
            report_diagnostics(ed, &diagnostics);
            if let Some(report) = report {
                report.diagnostics.extend(diagnostics);
            }
        }
    }
    // Names in settings.toml belong to a unit that binds no keys.
    for unknown in places::unknown(ed, None) {
        let diagnostic = Diagnostic::warning(unknown.at, unknown.message);
        report_diagnostics(ed, std::slice::from_ref(&diagnostic));
        let owner = ed.units.get(unknown.unit).map(|unit| Arc::clone(&unit.name));
        if let Some(report) = reports
            .iter_mut()
            .find(|r| r.ok() && Some(&r.name) == owner.as_ref())
        {
            report.diagnostics.push(diagnostic);
        }
    }
}

fn binding_place(ed: &Editor, unit: UnitId, origin: Option<source::Origin>) -> Arc<str> {
    origin
        .map(|at| Arc::from(at.to_string()))
        .or_else(|| ed.units.get(unit).map(|u| Arc::clone(&u.name)))
        .unwrap_or_default()
}

/// Only check surviving bindings after packages have installed their lazy command stubs.
fn unknown_commands(ed: &Editor, unit: UnitId, class: OwnerClass) -> Vec<Diagnostic> {
    use ned_core::keymap::describe;
    use ned_core::keymap::map::BoundSlot;

    let mut errors = Vec::new();
    let commands = &ed.reg.commands;
    for (id, map) in ed.reg.keymaps.iter() {
        for (at, slot) in source::slots(map) {
            let Some((binding, owner)) = slot.get(class) else {
                continue;
            };
            if *owner != unit {
                continue;
            }
            let Some(name) = describe::command_of(binding) else {
                continue;
            };
            if commands
                .id(name)
                .and_then(|id| commands.get(id))
                .is_some_and(|def| crate::api::help::is_defined(commands, def))
            {
                continue;
            }
            // An implicit prefix map's name already includes the preceding keys.
            let key = match at {
                BoundSlot::Key(key) => key.to_string(),
                BoundSlot::Default => "[t]".to_owned(),
                BoundSlot::Printable => "[printable]".to_owned(),
                BoundSlot::Remap(cmd) => {
                    format!("<remap> <{}>", commands.get(cmd).map_or("?", |d| &d.name))
                }
            };
            let place = binding_place(ed, unit, source::origin(ed, id, at, class, unit));
            errors.push(Diagnostic {
                level: DiagnosticLevel::Error,
                place,
                message: format!("unknown command `{name}` for {} {key}", map.name).into(),
            });
        }
    }
    errors.sort_by(|a, b| (&a.place, &a.message).cmp(&(&b.place, &b.message)));
    errors
}

/// A plugin may define a map or attach a prefix after binding its keys.
fn keymap_warnings(ed: &mut Editor, unit: UnitId, class: OwnerClass) -> Vec<Diagnostic> {
    if let Some(pending) = ed.ext.get_mut::<PendingKeymaps>()
        && pending.loads > 0
    {
        if !pending.units.contains(&(unit, class)) {
            pending.units.push((unit, class));
        }
        return Vec::new();
    }
    let maps = source::unknown_keymaps(ed, unit, class);
    name_warnings(ed, unit, maps)
}

fn name_warnings(ed: &mut Editor, unit: UnitId, maps: source::UnknownMaps) -> Vec<Diagnostic> {
    let mut warnings: Vec<Diagnostic> = maps
        .into_iter()
        .map(|(map, origin)| {
            let message = match places::instead_of(&map) {
                Some(used) => format!("keys in {map} never run; use {used}"),
                None => format!("unknown keymap {map}"),
            };
            Diagnostic::warning(binding_place(ed, unit, origin), message)
        })
        .collect();
    let names = places::unknown(ed, Some(unit)).into_iter();
    warnings.extend(names.map(|unknown| Diagnostic::warning(unknown.at, unknown.message)));
    warnings
}

pub(crate) fn report_keymap_warnings(ed: &mut Editor, unit: UnitId, class: OwnerClass) -> Vec<Diagnostic> {
    let warnings = keymap_warnings(ed, unit, class);
    report_diagnostics(ed, &warnings);
    warnings
}

fn report_diagnostics(ed: &mut Editor, diagnostics: &[Diagnostic]) {
    for diagnostic in diagnostics {
        ed.messages.push(diagnostic.line());
    }
}

fn run_chunk(
    core: &AsyncCx,
    vm: &Vm,
    name: &str,
    code: Code<'_>,
    opts: &UnitOptions,
) -> (mlua::Result<MultiValue>, bool) {
    let interrupt = Arc::clone(&core.services().interrupt);
    let _busy = interrupt.busy();
    let chunk = match code {
        Code::Text(source) => vm
            .lua()
            .load(source)
            .set_name(format!("@{name}"))
            .set_mode(ChunkMode::Text)
            .into_function(),
        Code::Embedded(path) => embed::load(vm.lua(), path, &format!("@{name}"))
            .unwrap_or_else(|| Err(mlua::Error::runtime(format!("{path} is not built in")))),
    };
    let guard = vm.enter(core);
    // Disarm before leaving the entry, even on panic, so a late timeout cannot
    // interrupt the next unit.
    let watch = opts
        .timeout
        .and_then(|limit| interrupt::watch(limit, Arc::clone(&interrupt), Arc::from(name)));
    let unit = sampler::running_unit(name);
    let result = chunk.and_then(|f| f.call::<MultiValue>(()));
    if result.is_ok() {
        let _ = resolve_names(vm.lua());
    }
    drop(unit);
    drop(watch);
    let fired = guard.fired();
    drop(guard);
    (result, fired)
}

pub(crate) fn compile(lua: &Lua, name: &str, source: &[u8]) -> mlua::Result<()> {
    lua.load(source)
        .set_name(format!("@{name}"))
        .set_mode(ChunkMode::Text)
        .into_function()
        .map(drop)
}

fn outcome_of(core: &AsyncCx, err: &mlua::Error, fired: bool, name: &str, opts: &UnitOptions) -> UnitOutcome {
    if fired
        && let Some(after) = opts.timeout
        && let Some(last) = core.services().interrupt.last_interrupt()
        && matches!(&last.reason, InterruptReason::UnitTimeout(unit) if &**unit == name)
    {
        return UnitOutcome::TimedOut { after };
    }
    let origin = SourceLoc {
        file: Arc::from(name),
        line: 0,
    };
    match error::call_error(core, err, fired, &origin) {
        ScriptError::Raised {
            message, traceback, ..
        } => UnitOutcome::Failed { message, traceback },
        ScriptError::Interrupted(key) => UnitOutcome::Interrupted(key),
        other => UnitOutcome::Failed {
            message: Arc::from(format!("{name}: {other}")),
            traceback: None,
        },
    }
}

fn rollback(core: &AsyncCx, unit: UnitId) {
    if let Err(err) = core.update(|cx| ned_core::unit::rollback(cx, unit)) {
        tracing::error!(target: "ned_lua", "cannot roll back a load unit: {err}");
    }
}

fn report(core: &AsyncCx, unit: UnitReport, startup: bool) -> UnitReport {
    if let Err(err) = core.update(|cx| show_report(cx.editor(), &unit, startup)) {
        tracing::error!(target: "ned_lua", "cannot report a load unit: {err}");
    }
    unit
}

fn show_report(ed: &mut Editor, unit: &UnitReport, startup: bool) {
    for line in unit.lines() {
        ed.messages.push(line);
    }
    if startup && !unit.ok() {
        ed.message("[ned][error] Initialization failed with errors. Review Messages.");
    }
}

async fn read(core: &AsyncCx, path: &Path) -> Option<std::io::Result<Bytes>> {
    let vfs = Arc::clone(&core.services().vfs);
    match vfs.read(path).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        result => Some(result),
    }
}

/// A missing file produces no report.
pub async fn run_file(core: &AsyncCx, name: &str, path: &Path, opts: &UnitOptions) -> Option<UnitReport> {
    match read(core, path).await? {
        Ok(source) => Some(run_source(core, name, &source, opts)),
        Err(err) => {
            let message = format!("{name}: cannot read {}: {err}", path.display());
            Some(report(
                core,
                UnitReport::failed(name, message, Duration::ZERO),
                opts.startup,
            ))
        }
    }
}

pub async fn run_startup(core: &AsyncCx, config_dir: &Path) -> Vec<UnitReport> {
    if let Some(vm) = Vm::of(core)
        && let Err(err) = require::set_config_dir(vm.lua(), config_dir)
    {
        tracing::warn!(target: "ned_lua", "cannot set the module path: {err}");
    }
    let mut reports: Vec<UnitReport> = run_settings(core, config_dir).await.into_iter().collect();
    reports.extend(run_init(core, config_dir, &UnitOptions::startup()).await);
    finish_command_settings(core, &mut reports);
    reports
}

pub async fn run_init(core: &AsyncCx, config_dir: &Path, opts: &UnitOptions) -> Vec<UnitReport> {
    let vfs = Arc::clone(&core.services().vfs);
    let real = vfs.canonicalize(config_dir).await.ok();
    let vm = Vm::of(core);
    if let Some(vm) = &vm {
        vm.shared().units.config_real.replace(real);
    }
    let mut reports = Vec::new();
    for name in STARTUP_FILES {
        let path = config_dir.join(name);
        let file = run_file(core, name, &path, opts).await;
        // A change from the previous file can run while this one is being read.
        if let Some(vm) = &vm
            && let Some(checked) = vm.shared().units.checked_units.borrow_mut().as_mut()
        {
            reports.append(checked);
        }
        reports.extend(file);
    }
    reports
}

fn requested_scheme(ed: &Editor) -> Option<String> {
    let id = ed.reg.options.id(SCHEME_OPTION)?;
    options::value(ed, id, None, None).as_str().map(str::to_owned)
}

fn defer_scheme_read(core: &AsyncCx, name: &str) -> bool {
    core.update(|cx| {
        if let Some(pending) = cx.editor().ext.get_mut::<PendingKeymaps>()
            && pending.loads > 0
        {
            pending.unreadable = Some(name.to_owned());
            return true;
        }
        false
    })
    .unwrap_or(false)
}

fn fallback_warning(name: &str) -> String {
    format!("[ned][warning] {SCHEME_OPTION}: {name} did not load; using the shipped {FALLBACK_SCHEME}")
}

/// A startup file can select a different layout after the first one fell back. Keep the read
/// diagnostic, but only a failure of the final choice should open Messages over the user's file.
fn finish_scheme_read(ed: &mut Editor, name: &str, reports: &mut [UnitReport]) {
    let unit = scheme_unit(name);
    let Some(failed) = reports.iter_mut().find(|r| r.name.as_ref() == unit && !r.ok()) else {
        return;
    };
    if let Some(wanted) = requested_scheme(ed)
        && wanted != name
        && ed.ext.get::<SchemeInForce>().and_then(|s| s.0.as_deref()) == Some(wanted.as_str())
        && let UnitOutcome::Failed { message, .. } = &failed.outcome
    {
        let warning = Diagnostic::warning(unit, Arc::clone(message));
        ed.messages.push(warning.line());
        failed.diagnostics.push(warning);
        failed.outcome = UnitOutcome::Ok;
    } else {
        show_report(ed, failed, true);
        ed.message(fallback_warning(name));
    }
}

pub fn run_scheme(core: &AsyncCx, user_code: bool) -> Vec<UnitReport> {
    let name = core
        .update(|cx| {
            let ed = cx.editor();
            ed.ext.get_or_default::<UserSchemes>().enable(user_code);
            requested_scheme(ed)
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| FALLBACK_SCHEME.to_owned());
    let skipped = !user_code && is_only_users(core, &name);
    let mut reports = Vec::new();
    let mut deferred = false;
    if !skipped {
        let ran = load_scheme(core, &name);
        deferred = ran.failure == Some(ErrorKind::Io) && defer_scheme_read(core, &name);
        let report = if deferred {
            ran.report
        } else {
            report(core, ran.report, true)
        };
        // A user file named like the fallback can still fall back to the shipped file.
        let last_resort = name == FALLBACK_SCHEME && !users_have(core, &name);
        if report.ok() || last_resort {
            if report.ok() {
                scheme_changed(core, &name);
            }
            return vec![report];
        }
        reports.push(report);
    }
    if !deferred {
        let why = if skipped {
            format!(
                "[ned][warning] {SCHEME_OPTION}: {name} is yours, which this start skips; using {FALLBACK_SCHEME}"
            )
        } else {
            fallback_warning(&name)
        };
        if core.update(|cx| cx.editor().message(why.as_str())).is_err() {
            tracing::warn!(target: "ned_lua", "{why}");
        }
    }
    let fallback = run_source(
        core,
        &scheme_unit(FALLBACK_SCHEME),
        shipped_scheme_source(FALLBACK_SCHEME).as_bytes(),
        &UnitOptions::scheme(),
    );
    if fallback.ok() {
        scheme_changed(core, FALLBACK_SCHEME);
    }
    reports.push(fallback);
    reports
}

fn load_scheme(core: &AsyncCx, name: &str) -> Ran {
    run_unit(
        core,
        &scheme_unit(name),
        Code::Text(scheme_source(name).as_bytes()),
        &UnitOptions::scheme(),
        None,
    )
}

/// A live switch normally handles its own errors. During a check, run it once as a timed
/// scheme unit and give the watcher the result so it can keep the previous scheme on failure.
pub(crate) fn check_switch(lua: &Lua, name: String) -> mlua::Result<(Option<bool>, Option<String>)> {
    let shared = Shared::of(lua)?;
    let checks = &shared.units.checked_units;
    if checks.borrow().is_none() {
        return Ok((None, None));
    }
    let core = shared.core()?;
    let checked = report(&core, load_scheme(&core, &name).report, true);
    let result = (Some(checked.ok()), checked.outcome.error());
    if let Some(reports) = checks.borrow_mut().as_mut() {
        reports.push(checked);
    }
    Ok(result)
}

fn is_only_users(core: &AsyncCx, name: &str) -> bool {
    let shipped = embed::files()
        .any(|(path, _)| path.strip_prefix(SHIPPED_SCHEMES_DIR).and_then(scheme_of) == Some(name));
    let users = core
        .read(|r| {
            r.editor()
                .ext
                .get::<UserSchemes>()
                .is_some_and(|schemes| schemes.files.keys().any(|path| scheme_of(path) == Some(name)))
        })
        .unwrap_or(false);
    users && !shipped
}

fn users_have(core: &AsyncCx, name: &str) -> bool {
    core.read(|r| {
        r.editor()
            .ext
            .get::<UserSchemes>()
            .is_some_and(|schemes| schemes.sources().any(|(path, _)| scheme_of(path) == Some(name)))
    })
    .unwrap_or(false)
}

pub fn scheme_unit(name: &str) -> String {
    format!("scheme {name}")
}

pub fn scheme_source(name: &str) -> String {
    format!("return require(\"ned.layouts\").use({})", string_literal(name))
}

pub fn shipped_scheme_source(name: &str) -> String {
    format!(
        "return require(\"ned.layouts\").use({}, {{ shipped = true }})",
        string_literal(name)
    )
}

pub const SHIPPED_SCHEMES_DIR: &str = "ned/schemes/";

/// A failed read still shadows the shipped file. Report it only when loading that scheme.
type SchemeSources = BTreeMap<String, Result<Arc<str>, String>>;

/// Cache the user's key files so loading a scheme never blocks on file I/O.
#[derive(Default)]
pub struct UserSchemes {
    files: SchemeSources,
    /// `--safe` and `-Q` must ignore even cached user schemes.
    skipped: bool,
    /// The schemes' directory under the resolved configuration directory, for files saved through that path.
    real_dir: Option<PathBuf>,
}

impl UserSchemes {
    pub fn insert(&mut self, path: String, text: Arc<str>) {
        self.files.insert(path, Ok(text));
    }

    fn replace(&mut self, files: SchemeSources) -> Vec<Arc<str>> {
        let came_or_changed = files
            .iter()
            .filter(|(path, text)| self.files.get(*path) != Some(*text))
            .map(|(path, _)| path);
        let went = self.files.keys().filter(|path| !files.contains_key(*path));
        let changed: BTreeSet<&str> = came_or_changed
            .chain(went)
            .filter_map(|path| scheme_of(path))
            .collect();
        let changed = changed.into_iter().map(Arc::from).collect();
        self.files = files;
        changed
    }

    pub fn enable(&mut self, on: bool) {
        self.skipped = !on;
    }

    pub fn files(&self) -> impl Iterator<Item = (&str, &Arc<str>)> {
        self.sources()
            .filter_map(|(path, text)| Some((path, text.as_ref().ok()?)))
    }

    pub(crate) fn sources(&self) -> impl Iterator<Item = (&str, &Result<Arc<str>, String>)> {
        self.files
            .iter()
            .filter(|_| !self.skipped)
            .map(|(path, text)| (path.as_str(), text))
    }
}

pub fn user_scheme_chunk(ed: &Editor, rel: &str) -> String {
    match config_dir(ed) {
        Some(config) => abbreviate(&config.join(SCHEMES_DIR).join(rel)),
        None => format!("{SCHEMES_DIR}/{rel}"),
    }
}

pub fn user_scheme_text(ed: &Editor, chunk: &str) -> Option<Arc<str>> {
    let schemes = ed.ext.get::<UserSchemes>()?;
    schemes
        .files()
        .find(|(rel, _)| user_scheme_chunk(ed, rel) == chunk)
        .map(|(_, text)| Arc::clone(text))
}

/// Both `mine.lua` and `mine/git.lua` belong to `mine`.
pub fn scheme_of(path: &str) -> Option<&str> {
    let (name, rest) = match path.split_once('/') {
        Some((dir, file)) => (dir, Some(file)),
        None => (path.strip_suffix(".lua")?, None),
    };
    let file_ok = rest.is_none_or(|file| !file.contains('/') && file.ends_with(".lua"));
    (file_ok && is_scheme_name(name)).then_some(name)
}

async fn read_user_schemes(core: &AsyncCx, dir: &Path) -> SchemeSources {
    let vfs = Arc::clone(&core.services().vfs);
    let mut files = BTreeMap::new();
    let Ok(entries) = vfs.list_dir(dir).await else {
        return files;
    };
    let mut paths = Vec::new();
    for entry in &entries {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if name.ends_with(".lua") {
            paths.push(name.to_owned());
        } else if let Ok(inner) = vfs.list_dir(&dir.join(name)).await {
            paths.extend(
                inner
                    .iter()
                    .filter_map(|e| e.name.to_str())
                    .filter(|file| file.ends_with(".lua"))
                    .map(|file| format!("{name}/{file}")),
            );
        }
    }
    for path in paths.into_iter().filter(|path| scheme_of(path).is_some()) {
        let source = match vfs.read(&dir.join(&path)).await {
            Ok(bytes) => std::str::from_utf8(&bytes)
                .map(Arc::from)
                .map_err(|_| "not UTF-8".to_owned()),
            Err(err) => Err(err.to_string()),
        };
        files.insert(path, source);
    }
    files
}

/// Scheme cache keys use `/` on every platform.
fn below(path: &Path, dir: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path
        .strip_prefix(dir)
        .ok()?
        .components()
        .map(|part| match part {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    Some(parts?.join("/"))
}

fn scheme_file_of(ed: &Editor, path: &Path, real: Option<&Path>) -> Option<(String, Arc<str>)> {
    let dir = config_dir(ed)?.join(SCHEMES_DIR);
    let real_dir = ed.ext.get::<UserSchemes>().and_then(|s| s.real_dir.as_deref());
    let rel = below(path, &dir).or_else(|| {
        let real_dir = real_dir?;
        below(path, real_dir).or_else(|| below(real?, real_dir))
    })?;
    let name = Arc::<str>::from(scheme_of(&rel)?);
    Some((rel, name))
}

fn note_scheme_file(cx: &mut Cx<'_>, rel: String, name: Arc<str>, text: Arc<str>) {
    cx.editor().ext.get_or_default::<UserSchemes>().insert(rel, text);
    cx.emit(
        EventKind::Custom(Arc::from(SCHEME_SAVED)),
        None,
        vec![Value::Str(name)],
    );
}

/// Check the path before copying text. This hook runs for every buffer save.
fn scheme_saved(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(buffer) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some(b) = ed.buffers.get(buffer) else {
        return Ok(Value::Nil);
    };
    let Some(file) = b.file.as_ref() else {
        return Ok(Value::Nil);
    };
    let Some((rel, name)) = scheme_file_of(ed, &file.path, file.canonical.as_deref()) else {
        return Ok(Value::Nil);
    };
    let Some(sync) = ned_core::files::sync::state(ed, buffer) else {
        return Ok(Value::Nil);
    };
    let saved = sync.base();
    let text = Arc::from(saved.slice(0..saved.len()).to_string());
    note_scheme_file(cx, rel, name, text);
    Ok(Value::Nil)
}

/// `keys.export` sends path and text after the event's empty buffer slot.
fn scheme_written(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let [_, Value::Str(path), Value::Str(text), ..] = args
        && let Some((rel, name)) = scheme_file_of(cx.editor(), Path::new(&**path), None)
    {
        note_scheme_file(cx, rel, name, Arc::clone(text));
    }
    Ok(Value::Nil)
}

fn schemes_listed(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    ned_core::menu::settings::rebuild_lazy(cx.editor());
    Ok(Value::Nil)
}

/// Emit `keys.saved` for external changes too so the active scheme follows them.
pub async fn reread_user_schemes(core: &AsyncCx) {
    let dir = core
        .read(|r| {
            let ed = r.editor();
            let skipped = ed.ext.get::<UserSchemes>().is_some_and(|s| s.skipped);
            config_dir(ed).filter(|_| !skipped)
        })
        .ok()
        .flatten();
    let Some(config) = dir else {
        return;
    };
    let (files, real_dir) = schemes_in(core, &config).await;
    let _ = core.update(|cx| {
        let user = cx.editor().ext.get_or_default::<UserSchemes>();
        user.real_dir = real_dir;
        let changed = user.replace(files);
        for name in changed {
            cx.emit(
                EventKind::Custom(Arc::from(SCHEME_SAVED)),
                None,
                vec![Value::Str(name)],
            );
        }
    });
}

const KEYS_DIR: &str = "ned/keys/";

const SET_LIST: &str = "areas";

/// Load areas in `keys/areas.lua` order so extensions can override earlier bindings.
/// Separate units keep one broken area from undoing the others.
pub fn run_keys(core: &AsyncCx) -> Vec<UnitReport> {
    let opts = UnitOptions {
        class: OwnerClass::Base,
        ..UnitOptions::startup()
    };
    let reports: Vec<UnitReport> = key_files(core)
        .into_iter()
        .map(|(area, path)| {
            let name = format!("{KEY_FILE_UNIT}{area}");
            let ran = run_unit(core, &name, Code::Embedded(path), &opts, None).report;
            tracing::debug!(target: "ned_lua", "{name} {:.1} ms", ran.millis());
            if ran.ok() {
                ran
            } else {
                report(core, ran, opts.startup)
            }
        })
        .collect();
    let loaded: Vec<&UnitReport> = reports.iter().filter(|r| r.ok()).collect();
    if !loaded.is_empty() {
        let elapsed: Duration = loaded.iter().map(|r| r.elapsed).sum();
        let line = format!(
            "[ned][ok] keys ({} files) {:.1} ms",
            loaded.len(),
            tenths(elapsed)
        );
        if core.update(|cx| cx.editor().messages.push(line)).is_err() {
            tracing::warn!(target: "ned_lua", "cannot report the key files");
        }
    }
    reports
}

/// If the list fails to load, run all embedded key files in area order.
fn key_files(core: &AsyncCx) -> Vec<(&'static str, &'static str)> {
    let mut embedded: BTreeMap<&'static str, &'static str> = embed::files()
        .filter_map(|(path, _)| Some((path.strip_prefix(KEYS_DIR)?.strip_suffix(".lua")?, path)))
        .collect();
    let Some(listed) = embedded.remove(SET_LIST).and_then(|path| set_list(core, path)) else {
        return embedded.into_iter().collect();
    };
    let mut warnings = Vec::new();
    let mut files = Vec::with_capacity(listed.len());
    for area in &listed {
        match embedded.remove_entry(area.as_str()) {
            Some(file) => files.push(file),
            None if files.iter().any(|&(done, _)| done == area.as_str()) => {
                warnings.push(format!(
                    "[ned][warning] keys: keys/{SET_LIST}.lua lists {area} twice"
                ));
            }
            None => warnings.push(format!(
                "[ned][warning] keys: keys/{SET_LIST}.lua lists {area}, which has no file"
            )),
        }
    }
    warnings.extend(
        embedded
            .keys()
            .map(|area| format!("[ned][warning] keys: {area}.lua is not in keys/{SET_LIST}.lua")),
    );
    let report = |cx: &mut Cx<'_>| warnings.iter().for_each(|w| cx.editor().message(w.as_str()));
    if !warnings.is_empty() && core.update(report).is_err() {
        tracing::warn!(target: "ned_lua", "cannot report the key files the set's list misses");
    }
    files
}

fn set_list(core: &AsyncCx, path: &str) -> Option<Vec<String>> {
    let vm = Vm::of(core)?;
    let listed = embed::load(vm.lua(), path, &format!("@{KEY_FILE_UNIT}{SET_LIST}"))
        .unwrap_or_else(|| Err(mlua::Error::runtime(format!("{path} is not built in"))))
        .and_then(|f| f.call::<Vec<String>>(()));
    match listed {
        Ok(listed) => Some(listed),
        Err(err) => {
            let why = format!("[ned][error] keys: keys/{SET_LIST}.lua: {err}; running every key file");
            if core.update(|cx| cx.editor().message(why.as_str())).is_err() {
                tracing::warn!(target: "ned_lua", "{why}");
            }
            None
        }
    }
}

const SCHEME_OPTION: &str = "keys.scheme";

pub const FALLBACK_SCHEME: &str = "emacs";

fn scheme_changed(core: &AsyncCx, name: &str) {
    // The core is never borrowed between the polls of a task.
    let _ = core.update(|cx| announce_scheme(cx, name));
}

pub(crate) fn announce_scheme(cx: &mut Cx<'_>, name: &str) {
    let announced = cx.editor().ext.get_or_default::<SchemeInForce>();
    if announced.0.as_deref() == Some(name) {
        return;
    }
    announced.0 = Some(Arc::from(name));
    cx.emit(EventKind::KeysSchemeChanged, None, vec![Value::from(name)]);
}

/// Publishes the scheme in force after its Lua handler applied the requested layout or restored the old one.
fn after_scheme_switch(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    ned_core::keymap::map::bind_after_scheme(ed);
    if let Some(id) = ed.reg.options.id(SCHEME_OPTION)
        && let Value::Str(name) = options::value(ed, id, None, None)
    {
        announce_scheme(cx, &name);
    }
    Ok(Value::Nil)
}

async fn schemes_in(core: &AsyncCx, config: &Path) -> (SchemeSources, Option<PathBuf>) {
    let dir = config.join(SCHEMES_DIR);
    let vfs = &core.services().vfs;
    let real = match vfs.canonicalize(&dir).await {
        Ok(real) => Some(real),
        Err(_) => vfs
            .canonicalize(config)
            .await
            .ok()
            .map(|path| path.join(SCHEMES_DIR)),
    };
    (read_user_schemes(core, &dir).await, real)
}

/// Load themes before settings. Defer unknown options and themes until Lua has had
/// a chance to define them.
pub async fn run_settings(core: &AsyncCx, config_dir: &Path) -> Option<UnitReport> {
    // Both read on the I/O pool, so the cache costs the first window no round trip of its own.
    let (cache, report) =
        futures_util::future::join(read_early_cache(core), load_settings(core, config_dir)).await;
    if let Some(cache) = cache {
        // This update cannot be reentrant. No editor borrow survives between task polls.
        let _ = core.update(|cx| {
            let start = EarlyStart::new(cx.editor(), cache);
            cx.editor().ext.insert(start);
        });
    }
    report
}

/// Treat unreadable or foreign caches as empty. `startup.idle` rewrites them.
async fn read_early_cache(core: &AsyncCx) -> Option<EarlyCache> {
    let path = core
        .read(|r| {
            let ed = r.editor();
            let starting = ed.ext.get::<StartupInfo>().is_some_and(|info| info.user_code())
                && ed.ext.get::<EarlyStart>().is_none();
            if !starting {
                return None;
            }
            let dirs = ed.ext.get::<Dirs>()?;
            Some(dirs.state().join(EARLY_CACHE_FILE))
        })
        .ok()??;
    let cache = match read(core, &path).await {
        Some(Ok(bytes)) => std::str::from_utf8(&bytes).ok().and_then(EarlyCache::parse),
        Some(Err(_)) | None => None,
    };
    Some(cache.unwrap_or_default())
}

/// Small files need no second trip to a worker. For large files, build and drop the TOML tree there.
async fn parse_settings(core: &AsyncCx, bytes: Bytes) -> Result<(Vec<Setting>, Vec<SettingsError>), String> {
    const INLINE_BYTES: usize = 16 * 1024;
    let small = bytes.len() <= INLINE_BYTES;
    let parse = move || {
        let text = std::str::from_utf8(&bytes).map_err(|_| format!("{SETTINGS_FILE}: not UTF-8"))?;
        SettingsFile::parse(text)
            .map(SettingsFile::into_settings)
            .map_err(|err| err.to_string())
    };
    if small {
        return parse();
    }
    core.services()
        .cpu
        .run(Prio::Interactive, CancelToken::never(), move |_| parse())
        .await
        .map_err(|err| format!("{SETTINGS_FILE}: {err}"))?
}

async fn load_settings(core: &AsyncCx, config_dir: &Path) -> Option<UnitReport> {
    let started = Instant::now();
    let themes = read_themes(core, &config_dir.join(THEMES_DIR)).await;
    let (schemes, real_dir) = schemes_in(core, config_dir).await;
    let _ = core.update(|cx| {
        cx.editor().ext.insert(SettingsBaseline::default());
        let user = cx.editor().ext.get_or_default::<UserSchemes>();
        user.files = schemes;
        user.real_dir = real_dir;
    });
    let settings = read(core, &config_dir.join(SETTINGS_FILE)).await;
    if themes.is_empty() && settings.is_none() {
        return None;
    }
    let mut parsed = match settings {
        None => Ok((Vec::new(), Vec::new())),
        Some(Err(err)) => Err(format!("{SETTINGS_FILE}: cannot read it: {err}")),
        Some(Ok(bytes)) => parse_settings(core, bytes).await,
    };
    let applied = core.update(|cx| {
        let mut found = define_themes(cx, themes);
        let unit = cx.editor().units.open(SETTINGS_FILE);
        cx.editor().ext.insert(DeferredSettings::default());
        cx.editor().ext.insert(LuaSettings {
            theme: None,
            startup: Some(Vec::new()),
        });
        if let Ok((settings, warnings)) = &mut parsed {
            for warning in warnings {
                let place = format!("{SETTINGS_FILE}:{}:{}", warning.line, warning.column);
                found.push(Diagnostic::warning(place, warning.message.as_str()));
            }
            let mut baseline = SettingsBaseline::default();
            for setting in settings.iter() {
                let warning = apply_setting(cx, unit, setting);
                if setting.value.is_object() && warning.is_some() {
                    baseline.rejected_tables.insert(setting.option.clone());
                }
                // Lua may supply the theme or one of its parents. Keep the last choice in file order.
                if setting.option == face::theme::UI_THEME.name
                    && setting.value.is_string()
                    && let Some(saved) = cx.editor().ext.get_mut::<LuaSettings>()
                {
                    saved.theme = warning.map(|why| (unit, setting.clone(), why));
                    continue;
                }
                let Some(warning) = warning else {
                    continue;
                };
                if awaits_command(cx.editor(), setting) {
                    cx.editor()
                        .ext
                        .get_or_default::<PendingCommandSettings>()
                        .0
                        .push((unit, setting.clone()));
                } else {
                    found.push(warning);
                }
            }
            // Save compares with the file even when init.lua masks a loaded option.
            baseline.entries = std::mem::take(settings);
            cx.editor().ext.insert(baseline);
        }
        found
    });
    let found = match applied {
        Ok(found) => found,
        Err(err) => {
            return Some(UnitReport::failed(
                SETTINGS_FILE,
                err.to_string(),
                started.elapsed(),
            ));
        }
    };
    let outcome = match parsed {
        Ok(_) => UnitOutcome::Ok,
        Err(message) => UnitOutcome::Failed {
            message: Arc::from(message),
            traceback: None,
        },
    };
    let unit = UnitReport {
        name: Arc::from(SETTINGS_FILE),
        outcome,
        elapsed: started.elapsed(),
        rolled_back: Registered::default(),
        io: Duration::ZERO,
        diagnostics: found,
    };
    Some(report(core, unit, true))
}

struct LuaSettings {
    theme: Option<(UnitId, Setting, Diagnostic)>,
    startup: Option<Vec<Diagnostic>>,
}

/// Apply the saved values in file order before Lua can read or override the new option.
/// The defining unit owns the writes so that rolling it back also undoes their effects.
pub(crate) fn apply_saved_option(lua: &Lua, owner: UnitId, id: OptionId, name: &str) -> mlua::Result<()> {
    let entries = crate::api::core(lua)?
        .read(|r| {
            r.editor()
                .ext
                .get::<DeferredSettings>()
                .into_iter()
                .flat_map(|saved| &saved.0)
                .filter(|setting| setting.option == name)
                .cloned()
                .collect::<Vec<_>>()
        })
        .map_err(|err| crate::api::reentrant(lua, err))?;
    for setting in entries {
        let started = crate::api::update(lua, |cx, _| start_setting(cx, owner, id, &setting))?;
        // A Lua applier only finishes once the update releases the editor.
        if let Err(err) = started.and_then(|pending| pending.result()) {
            let warning = setting_warning(&setting, err.to_string());
            crate::api::update(lua, |cx, _| {
                let ed = cx.editor();
                if let Some(warnings) = ed.ext.get_mut::<LuaSettings>().and_then(|s| s.startup.as_mut()) {
                    warnings.push(warning);
                } else {
                    ed.messages.push(warning.line());
                }
            })?;
        }
    }
    Ok(())
}

fn finish_lua_settings(cx: &mut Cx<'_>, report: &mut UnitReport) {
    let ed = cx.editor();
    let Some(saved) = ed.ext.get_mut::<LuaSettings>() else {
        return;
    };
    let Some(mut warnings) = saved.startup.take() else {
        return;
    };
    let theme = saved.theme.take();
    for setting in &ed.ext.get_or_default::<DeferredSettings>().0 {
        if ed.reg.options.id(&setting.option).is_none() {
            warnings.push(setting_warning(
                setting,
                format!("unknown option `{}`", setting.option),
            ));
        }
    }
    if let Some((unit, setting, warning)) = theme {
        let held = ed
            .reg
            .options
            .id(&setting.option)
            .and_then(|id| options::held(ed, id, &OptScope::Global));
        if held.is_none_or(|(_, p)| matches!(p.source, Source::SettingsToml { .. })) {
            warnings.extend(apply_setting(cx, unit, &setting));
        } else if let Some(name) = setting.value.as_str()
            && face::theme_origin(ed, name).is_none()
        {
            warnings.push(warning);
        }
    }
    report_diagnostics(cx.editor(), &warnings);
    report.diagnostics.extend(warnings);
}

/// Lists in settings.toml can name commands that the scheme or init.lua has yet to define.
#[derive(Default)]
struct PendingCommandSettings(Vec<(UnitId, Setting)>);

fn awaits_command(ed: &Editor, setting: &Setting) -> bool {
    let Some(def) = ed
        .reg
        .options
        .id(&setting.option)
        .and_then(|id| ed.reg.options.get(id))
    else {
        return false;
    };
    matches!(&def.ty, OptType::List(item) if matches!(item.as_ref(), OptType::Command))
        && setting.value.as_array().is_some_and(|items| {
            items.iter().filter_map(|v| v.as_str()).any(|name| {
                ed.reg
                    .commands
                    .id(name)
                    .and_then(|id| ed.reg.commands.get(id))
                    .is_none_or(|cmd| cmd.flags.contains(CmdFlags::PLACEHOLDER))
            })
        })
}

/// Keep unresolved lists for lazy packages. A Lua override wins until reload removes it.
pub fn finish_command_settings(core: &AsyncCx, reports: &mut [UnitReport]) {
    let _ = core.update(|cx| {
        let mut report = reports.iter_mut().find(|r| &*r.name == SETTINGS_FILE);
        if let Some(report) = report.as_deref_mut() {
            finish_lua_settings(cx, report);
        }
        let Some(pending) = cx.editor().ext.remove::<PendingCommandSettings>() else {
            return;
        };
        for (unit, setting) in pending.0 {
            let ed = cx.editor();
            let overridden = ed
                .reg
                .options
                .id(&setting.option)
                .is_some_and(|id| options::held(ed, id, &OptScope::Global).is_some());
            let waiting = awaits_command(ed, &setting);
            if !overridden
                && (!waiting || report.is_some())
                && let Some(warning) = apply_setting(cx, unit, &setting)
            {
                cx.editor().messages.push(warning.line());
                if let Some(report) = report.as_deref_mut() {
                    report.diagnostics.push(warning);
                }
            }
            if waiting || overridden {
                cx.editor()
                    .ext
                    .get_or_default::<PendingCommandSettings>()
                    .0
                    .push((unit, setting));
            }
        }
    });
}

async fn read_themes(core: &AsyncCx, dir: &Path) -> Vec<(String, Result<String, String>)> {
    let vfs = Arc::clone(&core.services().vfs);
    let Ok(entries) = vfs.list_dir(dir).await else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .iter()
        .filter_map(|e| e.name.to_str().map(str::to_owned))
        .filter(|name| name.ends_with(".toml"))
        .collect();
    names.sort();
    let mut themes = Vec::with_capacity(names.len());
    for name in names {
        let text = match vfs.read(&dir.join(&name)).await {
            Ok(bytes) => String::from_utf8(bytes.to_vec()).map_err(|_| "not UTF-8".to_owned()),
            Err(err) => Err(err.to_string()),
        };
        themes.push((name, text));
    }
    themes
}

/// Give each file its own unit so the theme watcher can remove it on deletion.
fn define_themes(cx: &mut Cx<'_>, themes: Vec<(String, Result<String, String>)>) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    for (name, text) in themes {
        let place = format!("{THEMES_DIR}/{name}");
        match text.and_then(|text| face::theme::parse(&text, &place).map_err(|err| err.to_string())) {
            Ok(def) => {
                let unit = cx.editor().units.open(&place);
                face::define_theme(&mut Registrar::new(cx.editor(), unit, OwnerClass::User), def);
            }
            Err(message) => found.push(Diagnostic::warning(place, message)),
        }
    }
    found
}

fn setting_warning(setting: &Setting, message: String) -> Diagnostic {
    let place = format!("{SETTINGS_FILE}:{}:{}", setting.line, setting.column);
    Diagnostic::warning(place, message)
}

fn apply_setting(cx: &mut Cx<'_>, unit: UnitId, setting: &Setting) -> Option<Diagnostic> {
    let warn = |message| Some(setting_warning(setting, message));
    if let Some(face_name) = setting.option.strip_prefix("faces.") {
        return match face_spec(cx, &setting.value) {
            Ok(spec) => {
                face::set_override(
                    &mut Registrar::new(cx.editor(), unit, OwnerClass::User),
                    face_name,
                    spec,
                );
                None
            }
            Err(message) => warn(format!("{}: {message}", setting.option)),
        };
    }
    let Some(option) = cx.editor().reg.options.id(&setting.option) else {
        cx.editor()
            .ext
            .get_or_default::<DeferredSettings>()
            .0
            .push(setting.clone());
        return None;
    };
    match start_setting(cx, unit, option, setting).and_then(|p| p.result()) {
        Ok(()) => None,
        Err(err) => warn(err.to_string()),
    }
}

fn start_setting(
    cx: &mut Cx<'_>,
    unit: UnitId,
    option: OptionId,
    setting: &Setting,
) -> Result<options::Pending, OptionError> {
    let request = setting_request(option, setting);
    mention_modes(cx.editor(), unit, &request);
    options::start_for_unit(cx, vec![request], Rollback::Each, unit)
}

/// Has the modes in an option's new value looked up when loading ends.
pub(crate) fn mention_modes(ed: &mut Editor, unit: UnitId, request: &SetRequest) {
    let (Some(value), Some(at)) = (&request.value, request.source.location()) else {
        return;
    };
    let mut modes = Vec::new();
    if let Some(def) = ed.reg.options.get(request.option) {
        def.ty.mode_names(value, &mut modes);
    }
    let at: Arc<str> = Arc::from(at);
    for mode in modes {
        places::mention(ed, unit, Wanted::Mode, mode, Arc::clone(&at));
    }
}

fn setting_request(option: OptionId, setting: &Setting) -> SetRequest {
    SetRequest {
        option,
        scope: OptScope::Global,
        value: Some(json_value(&setting.value)),
        source: Source::SettingsToml {
            line: u32::try_from(setting.line).unwrap_or(u32::MAX),
            col: u32::try_from(setting.column).unwrap_or(u32::MAX),
        },
    }
}

fn face_spec(cx: &mut Cx<'_>, value: &serde_json::Value) -> Result<ned_core::face::spec::FaceSpec, String> {
    let entry: FaceEntry = serde_json::from_value(value.clone()).map_err(|err| err.to_string())?;
    let desc = FaceDesc::parse(entry)?;
    let ed = cx.editor();
    Ok(desc.bind(|inherited| face::ensure_face(ed, inherited)))
}

fn json_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Nil,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Num(n.as_f64().unwrap_or(f64::NAN)), Value::Int),
        serde_json::Value::String(s) => Value::Str(Arc::from(s.as_str())),
        serde_json::Value::Array(items) => Value::List(items.iter().map(json_value).collect()),
        serde_json::Value::Object(fields) => Value::Map(std::rc::Rc::new(
            fields
                .iter()
                .map(|(k, v)| (Arc::from(k.as_str()), json_value(v)))
                .collect(),
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReloadError {
    /// A running unit would roll itself back.
    #[error("settings.reload cannot run inside a load unit")]
    InsideUnit,
    #[error("the configuration is being reloaded already")]
    Busy,
    #[error("no Lua VM")]
    NoVm,
    #[error("{0}")]
    Reentrant(String),
}

impl ned_base::Kinded for ReloadError {
    fn kind(&self) -> ErrorKind {
        match self {
            ReloadError::InsideUnit | ReloadError::Reentrant(_) => ErrorKind::Reentrant,
            ReloadError::Busy => ErrorKind::Busy,
            ReloadError::NoVm => ErrorKind::Internal,
        }
    }
}

type ReloadAppliers = BTreeMap<&'static str, fn(&mut Cx<'_>)>;

pub fn reloading(ed: &Editor) -> bool {
    ed.ext
        .get::<Vm>()
        .is_some_and(|vm| vm.shared().units.reloading.borrow().is_some())
}

/// Runs an option's effect now, or once with its final value before the current reload returns.
/// A queued `config.reloaded` subscriber could already be seeing the next reload's rollback.
pub fn apply_after_reload(cx: &mut Cx<'_>, name: &'static str, apply: fn(&mut Cx<'_>)) {
    if let Some(vm) = cx.editor().ext.get::<Vm>()
        && let Some(pending) = vm.shared().units.reloading.borrow_mut().as_mut()
    {
        pending.insert(name, apply);
        return;
    }
    apply(cx);
}

struct Reload<'a> {
    core: &'a AsyncCx,
    units: &'a UnitState,
}

impl Reload<'_> {
    fn finish(&self, cx: &mut Cx<'_>, reports: &mut [UnitReport]) {
        if let Some(pending) = self.units.reloading.take() {
            for apply in pending.into_values() {
                apply(cx);
            }
            finish_keymap_checks(cx.editor(), reports);
        }
    }
}

impl Drop for Reload<'_> {
    fn drop(&mut self) {
        // Cancellation during a read leaves the options that survived rollback in force.
        if self.units.reloading.borrow().is_none() {
            return;
        }
        if let Err(err) = self.core.update(|cx| self.finish(cx, &mut [])) {
            self.units.reloading.take();
            tracing::error!(target: "ned_lua", "cannot finish a cancelled reload: {err}");
        }
    }
}

/// Reload the Lua files without rereading `settings.toml`. Evict modules loaded by
/// the configuration and any others under its `lua/` directory before rerunning it.
pub async fn reload(core: &AsyncCx) -> Result<Vec<UnitReport>, ReloadError> {
    let vm = Vm::of(core).ok_or(ReloadError::NoVm)?;
    let shared = std::rc::Rc::clone(vm.shared());
    let units = &shared.units;
    if units.running().is_some() {
        return Err(ReloadError::InsideUnit);
    }
    if units.reloading.borrow().is_some() {
        return Err(ReloadError::Busy);
    }
    let reload = Reload { core, units };
    // The rollback and the run again are one change of `env.vars`: an `env.set` stays unless the
    // configuration now sets its name differently.
    let _env_batch = core.services().env.option_batch();
    let config_units = units.config.take();
    let (config, themes) = core
        .update(|cx| {
            units.reloading.replace(Some(BTreeMap::new()));
            defer_keymap_checks(cx.editor());
            for &unit in config_units.iter().rev() {
                ned_core::unit::rollback(cx, unit);
            }
            let ed = cx.editor();
            ed.messages.push("[ned] Reloading the configuration");
            (
                config_dir(ed),
                ed.ext.get::<face::theme::RefreshThemes>().copied(),
            )
        })
        .map_err(|err| ReloadError::Reentrant(err.to_string()))?;
    if let Some(dir) = &config {
        require::refresh_checkout(core, dir.join("lua")).await;
        if let Some(face::theme::RefreshThemes(refresh)) = themes {
            refresh(core)
                .await
                .map_err(|err| ReloadError::Reentrant(err.to_string()))?;
        }
    } else {
        require::refresh(core).await;
    }
    reread_user_schemes(core).await;
    let mut reports = match config {
        Some(dir) => run_init(core, &dir, &UnitOptions::reload()).await,
        None => Vec::new(),
    };
    finish_command_settings(core, &mut reports);
    settle_options(core).await;
    let failed = !reports.iter().all(UnitReport::ok);
    core.update(|cx| {
        reload.finish(cx, &mut reports);
        cx.emit(EventKind::ConfigReloaded, None, Vec::new());
        let echo = if failed {
            "[ned][error] Reloading the configuration failed. Review Messages."
        } else {
            "[ned] Configuration reloaded"
        };
        cx.editor().message(echo);
    })
    .map_err(|err| ReloadError::Reentrant(err.to_string()))?;
    Ok(reports)
}

/// Evaluation replaces the previous unit of the same name. Evaluating a startup file
/// replaces its configuration unit so the next reload can still roll it back.
pub(crate) fn evaluate(lua: &Lua, core: &AsyncCx, name: &str, source: &[u8]) -> mlua::Result<MultiValue> {
    let shared = Shared::of(lua)?;
    let units = &shared.units;
    let real = units.config_real.borrow().clone();
    let startup = core
        .read(|r| startup_file(r.editor(), real.as_deref(), name))
        .ok()
        .flatten();
    // Compile before rollback so a syntax error preserves the previous registrations.
    let unit_name = startup.unwrap_or(name);
    if let Err(err) = compile(lua, unit_name, source) {
        let outcome = outcome_of(core, &err, false, unit_name, &UnitOptions::evaluation());
        let message = outcome.error().unwrap_or_default();
        let refused = UnitReport {
            outcome,
            ..UnitReport::failed(unit_name, String::new(), Duration::ZERO)
        };
        report(core, refused, false);
        return Err(mlua::Error::external(error::ApiError {
            kind: ErrorKind::User,
            message,
        }));
    }
    // Preserve the unit's position for rollback on `settings.reload`.
    let mut place = None;
    let previous = match startup {
        Some(file) => {
            let config = units.config.borrow().clone();
            let found = core
                .read(|r| {
                    config
                        .iter()
                        .position(|&unit| r.editor().units.get(unit).is_some_and(|u| &*u.name == file))
                })
                .ok()
                .flatten();
            place = found;
            found.map(|i| units.config.borrow_mut().remove(i))
        }
        None => units.evaluated.borrow_mut().remove(name),
    };
    // Replacing the evaluation is one change of `env.vars`, as `settings.reload` is.
    let env_batch = core.services().env.option_batch();
    if let Some(unit) = previous {
        rollback(core, unit);
    }
    let ran = {
        let _evaluating = Raised::raise(&units.evaluating);
        run_unit(
            core,
            unit_name,
            Code::Text(source),
            &UnitOptions::evaluation(),
            None,
        )
    };
    drop(env_batch);
    match ran.unit {
        Some(unit) => {
            // A successful evaluation omits the load report, but its warnings still apply.
            if !ran.report.diagnostics.is_empty() {
                let _ = core.update(|cx| report_diagnostics(cx.editor(), &ran.report.diagnostics));
            }
            if startup.is_some() {
                let mut config = units.config.borrow_mut();
                let at = place.unwrap_or(config.len()).min(config.len());
                config.insert(at, unit);
            } else {
                units.evaluated.borrow_mut().insert(Arc::from(name), unit);
            }
            Ok(ran.values)
        }
        None => {
            let message = ran.report.outcome.error().unwrap_or_default();
            let interrupted = matches!(ran.report.outcome, UnitOutcome::Interrupted(_));
            report(core, ran.report, false);
            // Echo the error as given. It already names the unit and line.
            let kind = if interrupted {
                ErrorKind::Quit
            } else {
                ErrorKind::User
            };
            Err(mlua::Error::external(error::ApiError { kind, message }))
        }
    }
}

fn eval(lua: &Lua, (chunk, opts): (mlua::LuaString, Option<Table>)) -> mlua::Result<MultiValue> {
    let name = match &opts {
        Some(opts) => opts.get::<Option<String>>("name")?,
        None => None,
    };
    let name = name.unwrap_or_else(|| EVAL_UNIT.to_owned());
    let core = crate::api::core(lua)?;
    evaluate(lua, &core, &name, &chunk.as_bytes())
}

async fn reload_lua(lua: Lua, (): ()) -> mlua::Result<Table> {
    let core = crate::api::calling_task(&lua)?.core;
    let reports = reload(&core)
        .await
        .map_err(|err| error::raise(&lua, ned_base::Kinded::kind(&err), err))?;
    let list = lua.create_table()?;
    for unit in reports {
        let entry = lua.create_table()?;
        entry.set("unit", &*unit.name)?;
        entry.set("status", status_name(unit.outcome.status()))?;
        entry.set("error", unit.outcome.error())?;
        list.push(entry)?;
    }
    Ok(list)
}

fn status_name(status: UnitStatus) -> &'static str {
    match status {
        UnitStatus::Ok => "ok",
        UnitStatus::Error => "error",
        UnitStatus::Timeout => "timeout",
        UnitStatus::Interrupted => "interrupted",
    }
}

fn reload_command(core: AsyncCx, _inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        reload(&core)
            .await
            .map(drop)
            .map_err(|err| CmdError::user(err.to_string()))
    })
}

/// Reuse last run's first-window values only where `settings.toml` is unchanged.
pub fn early_options(ed: &Editor) -> Vec<(Arc<str>, Value)> {
    frame::first_window(ed)
}

pub(crate) fn config_dir(ed: &Editor) -> Option<PathBuf> {
    ed.ext.get::<Dirs>().map(|dirs| dirs.config().to_path_buf())
}

/// `ned-edit` names file units by their visited paths. Either the configuration
/// directory or the visited file may be a symlink.
fn startup_file(ed: &Editor, real: Option<&Path>, name: &str) -> Option<&'static str> {
    let dir = config_dir(ed)?;
    let path = Path::new(name);
    let canonical = || {
        ed.buffers
            .iter()
            .find_map(|(_, b)| b.file.as_ref().filter(|f| f.path == path)?.canonical.clone())
    };
    STARTUP_FILES.into_iter().find(|file| {
        path == dir.join(file)
            || real.is_some_and(|real| {
                let real = real.join(file);
                path == real || canonical().is_some_and(|c| c == real)
            })
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let owner = reg.unit();
    subscribe_with(
        reg,
        Subscription {
            id: ned_base::SubId::default(),
            kind: EventKind::AnyOptionChanged,
            priority: -100,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(after_scheme_switch)),
            owner,
        },
        SubOptions {
            kinds: None,
            about: Some(Arc::from(SCHEME_OPTION)),
        },
    );
    for (kind, callback) in [
        (
            EventKind::BufferSaved,
            scheme_saved as fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>,
        ),
        (EventKind::Custom(Arc::from(SCHEME_WRITTEN)), scheme_written),
        (EventKind::KeysSchemeChanged, schemes_listed),
        (EventKind::Custom(Arc::from(SCHEME_SAVED)), schemes_listed),
    ] {
        reg.on(Subscription {
            id: ned_base::SubId::default(),
            kind,
            priority: 0,
            scope: Scope::Global,
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(callback)),
            owner,
        });
    }
    reg.command(
        CommandDef::anywhere(
            RELOAD_COMMAND,
            "Roll back init.lua, local.lua and macros.lua, refresh the require cache and load them again \
             (settings.toml is not read again).",
            Handler::Async(reload_command),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    crate::api::install_with(reg, "config", |vm| {
        let config = vm.namespace("config")?;
        config.set("eval", vm.lua().create_function(eval)?)?;
        config.set("reload", vm.lua().create_async_function(reload_lua)?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "the test's files, written on the test's thread"
    )]
    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("the directory");
        std::fs::write(path, text).expect("written");
    }

    #[test]
    fn large_settings_parse_on_a_worker_and_keep_key_positions() {
        use ned_app::headless::{Harness, HarnessOpts};

        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        h.run("settings", |core| async move {
            let mut text = String::new();
            for i in 0..4096 {
                text.push_str(&format!("key{i} = 1\n"));
            }
            text.push_str("frame = { title = '猫', opacity = 80 }\n");
            let budget = core.services().cpu.budget();
            let permits: Vec<_> = (0..=budget.size())
                .map(|_| budget.acquire(Prio::Interactive))
                .collect();
            let mut parse = std::pin::pin!(parse_settings(&core, Bytes::from(text)));
            assert!(futures_util::poll!(&mut parse).is_pending());
            drop(permits);
            let (settings, _) = parse.await.expect("parsed");
            let last = settings.last().expect("opacity");
            assert_eq!(
                (last.option.as_str(), last.line, last.column),
                ("frame.opacity", 4097, 24)
            );
        })
        .expect("settings loaded");
    }

    #[test]
    fn a_save_under_the_target_of_a_linked_keys_directory_finds_the_scheme() {
        use ned_app::headless::{Harness, HarnessOpts};

        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let config = h.isolation().dirs().config().to_path_buf();
        let dir = h.path("mykeys");
        write(&dir.join("mine.lua"), "return {}");
        write(&config.join("init.lua"), "");
        if !ned_platform::test_tools::symlink_or_skip(&dir, config.join(SCHEMES_DIR)) {
            return;
        }
        let real = h
            .run("settings", move |core| async move {
                run_settings(&core, &config).await;
                core.services().vfs.canonicalize(&dir).await.expect("real keys")
            })
            .expect("loaded");
        assert!(
            h.update(|cx| scheme_file_of(cx.editor(), &real.join("mine.lua"), None))
                .is_some()
        );
    }

    /// The scenario harness lacks the `StartupInfo` used by the first window.
    mod next_start {
        use std::time::Duration;

        use ned_app::headless::{Harness, HarnessOpts};
        use ned_core::option::{SetRequest, store};

        use super::*;

        const SETTINGS: &str = "[font]\nsize = 12.0\n";

        const SENTINEL: &str = "the schema a normal start wrote";

        #[expect(
            clippy::disallowed_methods,
            reason = "the test's files, read on the test's thread"
        )]
        fn read_file(path: &Path) -> Option<String> {
            std::fs::read_to_string(path).ok()
        }

        fn editor(settings: &str, cache: Option<&str>) -> Harness {
            let h = Harness::new(HarnessOpts::default()).expect("the harness starts");
            let dirs = h.isolation().dirs();
            write(&dirs.config().join(SETTINGS_FILE), settings);
            write(&dirs.config().join("settings.schema.json"), SENTINEL);
            if let Some(cache) = cache {
                write(&dirs.state().join(EARLY_CACHE_FILE), cache);
            }
            h
        }

        fn cache_file(h: &Harness) -> PathBuf {
            h.isolation().dirs().state().join(EARLY_CACHE_FILE)
        }

        fn schema(h: &Harness) -> Option<String> {
            read_file(&h.isolation().dirs().config().join("settings.schema.json"))
        }

        fn first_window(h: &mut Harness, info: StartupInfo, name: &str) -> Value {
            h.update(|cx| cx.editor().ext.insert(info));
            let config = h.isolation().dirs().config().to_path_buf();
            h.run("settings", move |core| async move {
                run_settings(&core, &config).await
            });
            let early = h.update(|cx| early_options(cx.editor()));
            early
                .into_iter()
                .find(|(n, _)| &**n == name)
                .map(|(_, value)| value)
                .expect("an early option")
        }

        fn run_init(h: &mut Harness, name: &str, value: Value) {
            h.update(|cx| {
                let option = cx.editor().reg.options.id(name).expect("defined");
                let request = SetRequest {
                    option,
                    scope: OptScope::Global,
                    value: Some(value),
                    source: Source::Session,
                };
                store::set_now(cx, request).expect("set");
            });
            end_startup(h);
        }

        fn end_startup(h: &mut Harness) {
            h.update(|cx| cx.emit(EventKind::StartupDone, None, Vec::new()));
            h.update(|cx| cx.emit(EventKind::StartupIdle, None, Vec::new()));
            h.settle();
        }

        #[test]
        fn the_next_start_makes_its_first_window_with_what_init_lua_set_last_run() {
            let mut last = editor(SETTINGS, None);
            let normal = StartupInfo::default();
            assert_eq!(
                first_window(&mut last, normal, "font.size"),
                Value::Num(12.0),
                "no cache yet"
            );
            run_init(&mut last, "font.size", Value::Num(16.0));
            let path = cache_file(&last);
            last.wait_for(|_| read_file(&path).is_some(), Duration::from_secs(20))
                .expect("startup.idle writes the cache");
            last.wait_for(
                |h| schema(h).is_some_and(|s| s != SENTINEL),
                Duration::from_secs(20),
            )
            .expect("and brings the schema up to date");
            let cached = read_file(&path).expect("the cache");

            let mut next = editor(SETTINGS, Some(&cached));
            assert_eq!(
                first_window(&mut next, normal, "font.size"),
                Value::Num(16.0),
                "init.lua's size"
            );
            let mut edited = editor("[font]\nsize = 13.0\n", Some(&cached));
            assert_eq!(
                first_window(&mut edited, normal, "font.size"),
                Value::Num(13.0),
                "a size settings.toml changed since wins"
            );
        }

        // After startup has drained, completed writes show up in the files and any
        // still waiting for I/O remain in the supervisor.
        fn assert_no_startup_writes(h: &Harness) {
            for (name, _) in h.core().live_tasks() {
                assert!(
                    !matches!(name.as_ref(), "early.cache" | "settings.schema"),
                    "unexpected startup task {name}"
                );
            }
        }

        /// `--safe` and `-Q` skip user option definitions, so they must leave the schema alone.
        #[test]
        fn a_bare_or_safe_start_reads_and_writes_neither_the_cache_nor_the_schema() {
            let cached = EarlyCache::of(
                &[(Arc::from("font.size"), Value::Num(12.0))],
                &[(Arc::from("font.size"), Value::Num(16.0))],
                None,
            )
            .render();
            let bare = StartupInfo {
                bare: true,
                ..StartupInfo::default()
            };
            let safe = StartupInfo {
                safe: true,
                ..StartupInfo::default()
            };
            for info in [bare, safe] {
                let mut h = editor(SETTINGS, Some(&cached));
                assert_eq!(
                    first_window(&mut h, info, "font.size"),
                    Value::Num(12.0),
                    "{info:?}"
                );
                run_init(&mut h, "font.size", Value::Num(20.0));
                assert_no_startup_writes(&h);
                assert_eq!(read_file(&cache_file(&h)).as_deref(), Some(&*cached), "{info:?}");
                assert_eq!(schema(&h).as_deref(), Some(SENTINEL), "{info:?}");
                let mut fresh = editor(SETTINGS, None);
                first_window(&mut fresh, info, "font.size");
                run_init(&mut fresh, "font.size", Value::Num(20.0));
                assert_no_startup_writes(&fresh);
                assert_eq!(read_file(&cache_file(&fresh)), None, "{info:?} writes no cache");
            }
        }
    }
}
