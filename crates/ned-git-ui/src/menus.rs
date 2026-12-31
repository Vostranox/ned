// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git menus come from `ned.git.menus`. Opening a menu rebuilds its tree from Lua.
//! Submenus reuse that definition and repository context. The menu engine keeps
//! arguments and history by menu name across rebuilds.

use std::ffi::OsStr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{CancelToken, UnitId};
use ned_complete::session::{Choice, SessionSpec, SortOrder, pick};
use ned_complete::source::fixed::StaticSource;
use ned_complete::source::{
    Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, deliver,
};
use ned_core::command::StaticPlace;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial, literal_fields};
use ned_core::keymap::LookupOpts;
use ned_core::keymap::describe::{KeyNames, doc_buffer};
use ned_core::keymap::map::{Binding, SlotKey};
use ned_core::menu::{
    self, DEFAULT_DETAIL, Group, MenuOption, MenuSpec, OptionKind, Suffix, SuffixAction, Switch,
};
use ned_core::prompt::dir_pivot::Origin;
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::PendingMenuInput;
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, OwnerClass};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::cli::version::GitVersion;
use ned_git::parse::quoted_path::{RepoPath, unquote};
use ned_git::parse::sequencer::SequenceKind;
use ned_git::repo::class::Classes;
use ned_git::repo::snapshot::ModuleStatus;
use ned_git::{NetworkOp, RepoHandle, WriteOp, WriteOutcome};
use ned_lua::Vm;
use ned_lua::mlua::{self, Table};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio_util::bytes::Bytes;

use crate::AsyncRun;
use crate::process_buffer::{self, GitRun};
use crate::remote::Direction::{Fetch, Push};
use crate::remote::{self, Direction};
use crate::sections::{self, MODE_MAP};
use crate::status::{self, STATUS_MODE};
use crate::submodule::Suits;

const MODULE: &str = "ned.git.menus";

const GIT_COMMAND_HISTORY: &str = "git-command";

pub(crate) const REVISION_HISTORY: &str = "git-revision";

const VARIABLE_COMMAND: &str = "git.menu_variable";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Branch,
    LocalBranches,
    Branches,
    OtherBranch,
    Shelved,
    TagRefs,
    NotesRefs,
    PushBranch,
    Remote,
    Remotes,
    FetchRemote,
    Destinations(Direction),
    PrimaryRemote,
    Upstream,
    PullUpstream,
    Module(Suits),
    Shallow,
    /// Git can update the remote-tracking HEAD during fetch.
    FollowRemoteHead,
    Git,
    Changes,
    Stashes,
    PatchSource,
    Status,
    InProgress,
    Log,
    Reflog,
    Rebasing,
    InteractiveRebase,
    Merging,
    CherryPicking,
    Reverting,
    Sequencing,
    /// A bisect can overlap another operation, such as a cherry-pick to test a commit.
    Bisecting,
    AmInProgress,
    NotesMerging,
    SparseCheckout,
    SparseDirectories,
    Upstreams,
    Worktree(crate::worktree::Target),
}

impl When {
    fn named(name: &str) -> Option<When> {
        Some(match name {
            "branch" => When::Branch,
            "local_branches" => When::LocalBranches,
            "branches" => When::Branches,
            "other_branch" => When::OtherBranch,
            "shelved" => When::Shelved,
            "tag_refs" => When::TagRefs,
            "notes_refs" => When::NotesRefs,
            "push_branch" => When::PushBranch,
            "in_progress" => When::InProgress,
            "interactive_rebase" => When::InteractiveRebase,
            "remote" => When::Remote,
            "remotes" => When::Remotes,
            "fetch_remote" => When::FetchRemote,
            "fetch_remotes" => When::Destinations(Fetch),
            "push_remotes" => When::Destinations(Push),
            "primary_remote" => When::PrimaryRemote,
            "upstream" => When::Upstream,
            "pull_upstream" => When::PullUpstream,
            "modules" => When::Module(Suits::Any),
            "populated" => When::Module(Suits::Populated),
            "unpopulated" => When::Module(Suits::Unpopulated),
            "registered" => When::Module(Suits::Registered),
            "shallow" => When::Shallow,
            "follow_remote_head" => When::FollowRemoteHead,
            "git" => When::Git,
            "changes" => When::Changes,
            "stashes" => When::Stashes,
            "patch_source" => When::PatchSource,
            "status" => When::Status,
            "log" => When::Log,
            "reflog" => When::Reflog,
            "rebasing" => When::Rebasing,
            "merging" => When::Merging,
            "cherry_picking" => When::CherryPicking,
            "reverting" => When::Reverting,
            "sequencing" => When::Sequencing,
            "bisecting" => When::Bisecting,
            "am_in_progress" => When::AmInProgress,
            "notes_merging" => When::NotesMerging,
            "sparse_checkout" => When::SparseCheckout,
            "sparse_directories" => When::SparseDirectories,
            "upstreams" => When::Upstreams,
            name => When::Worktree(crate::worktree::Target::named(name)?),
        })
    }

    fn holds(self, ctx: &MenuContext) -> bool {
        match self {
            When::Worktree(target) => target.matches_any(&ctx.worktrees),
            When::Branch => ctx.branch.is_some(),
            When::LocalBranches | When::Branches => ctx.refs.iter().any(|r| {
                r.starts_with("refs/heads/")
                    || (self == When::Branches && r.starts_with("refs/remotes/") && !r.ends_with("/HEAD"))
            }),
            When::OtherBranch => ctx.other_branch,
            When::Shelved => ctx.refs.iter().any(|r| r.starts_with("refs/shelved/")),
            When::TagRefs => ctx.refs.iter().any(|r| r.starts_with("refs/tags/")),
            When::NotesRefs => ctx.refs.iter().any(|r| r.starts_with("refs/notes/")),
            When::PushBranch => ctx.push_branch().is_some(),
            When::InProgress => ctx.sequence.is_some(),
            When::InteractiveRebase => ctx.sequence == Some(SequenceKind::Rebase { interactive: true }),
            When::Remote => ctx.remote().is_some(),
            When::Remotes => !ctx.config.remotes().is_empty(),
            When::FetchRemote => ctx.fetch_remote().is_some(),
            When::Destinations(direction) => ctx.config.destinations(direction).next().is_some(),
            When::PrimaryRemote => ctx.config.primary_fetch_remote().is_some(),
            When::Upstream => When::Destinations(Push).holds(ctx) || ctx.valid_upstream(Push).is_some(),
            When::PullUpstream => {
                When::Destinations(Fetch).holds(ctx)
                    || ctx.valid_upstream(Fetch).is_some()
                    || ctx.other_branch
            }
            // Before the first status, leave selection to the command's live check.
            When::Module(suits) => ctx.modules.as_ref().is_none_or(|rows| {
                rows.iter().any(|row| match suits {
                    Suits::Any => true,
                    Suits::Populated => row.populated != Some(false),
                    Suits::Unpopulated => row.populated != Some(true),
                    Suits::Registered => row.registered,
                })
            }),
            When::Shallow => ctx.shallow && When::Destinations(Fetch).holds(ctx),
            When::FollowRemoteHead => ctx.git_version.is_some_and(|v| v >= GitVersion::new(2, 48, 0)),
            When::Git => ctx.git_buffer,
            When::Changes => ctx.changes,
            When::Stashes => !ctx.no_stashes,
            When::PatchSource => ctx.patch_source,
            When::Status => ctx.status,
            When::Log => ctx.log,
            When::Reflog => ctx.reflog,
            When::Rebasing => matches!(ctx.sequence, Some(SequenceKind::Rebase { .. })),
            When::Merging => ctx.sequence == Some(SequenceKind::Merge),
            When::CherryPicking => ctx.sequence == Some(SequenceKind::CherryPick),
            When::Reverting => ctx.sequence == Some(SequenceKind::Revert),
            When::Sequencing => matches!(
                ctx.sequence,
                Some(SequenceKind::CherryPick | SequenceKind::Revert)
            ),
            When::Bisecting => ctx.bisecting || ctx.sequence == Some(SequenceKind::Bisect),
            When::AmInProgress => ctx.sequence == Some(SequenceKind::Am),
            When::NotesMerging => ctx.notes_merging,
            When::SparseCheckout => ctx.config.sparse_checkout(),
            When::SparseDirectories => ctx.config.sparse_directories(),
            When::Upstreams => ctx.upstreams().is_some(),
        }
    }

    fn needs_config(self) -> bool {
        !matches!(
            self,
            When::Git
                | When::Changes
                | When::Stashes
                | When::PatchSource
                | When::Status
                | When::Log
                | When::Reflog
                | When::Worktree(_)
                | When::Module(_)
        )
    }
}

pub(crate) fn git_true(value: &str) -> bool {
    ["true", "yes", "on", "1"]
        .iter()
        .any(|t| value.eq_ignore_ascii_case(t))
}

/// Git conditions are evaluated when building a menu, key predicates when drawing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Condition {
    /// A git condition, negated when its name started with `not_`.
    Git(When, bool),
    Predicate(Arc<str>),
}

impl Condition {
    fn named(name: &str) -> Condition {
        if let Some(w) = When::named(name) {
            return Condition::Git(w, false);
        }
        match name.strip_prefix("not_").and_then(When::named) {
            Some(w) => Condition::Git(w, true),
            None => Condition::Predicate(Arc::from(name)),
        }
    }

    fn is_git(name: &str) -> bool {
        matches!(Condition::named(name), Condition::Git(..))
    }

    fn needs_config(&self) -> bool {
        matches!(self, Condition::Git(w, _) if w.needs_config())
    }

    fn keeps(cond: Option<&Condition>, ctx: &MenuContext) -> bool {
        match cond {
            Some(Condition::Git(w, negated)) => w.holds(ctx) != *negated,
            Some(Condition::Predicate(_)) | None => true,
        }
    }

    fn predicate(cond: Option<&Condition>) -> Option<Arc<str>> {
        match cond {
            Some(Condition::Predicate(name)) => Some(Arc::clone(name)),
            Some(Condition::Git(..)) | None => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VariableKind {
    Choices(Vec<Arc<str>>),
    Remotes,
    /// An empty answer unsets the variable. Separate multiple values with commas.
    Read {
        multi: bool,
    },
    Upstream,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variable {
    /// The variable's name, a template (`branch.{branch}.rebase`).
    pub config: Arc<str>,
    pub kind: VariableKind,
    /// Fallback variable template, e.g. `pull.rebase`.
    pub fallback: Option<Arc<str>>,
    /// git's own default while both are unset (`false`).
    pub default: Option<Arc<str>>,
    pub global: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemAction {
    Command(Arc<str>),
    Menu(Arc<str>),
    /// Runs what the git buffers' map binds to this key.
    Binding(Arc<str>),
    /// Uses the key that runs this command in a Git buffer, or its alternative's key.
    Shortcut {
        command: Arc<str>,
        fallback: Option<Arc<str>>,
    },
    Variable(Variable),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemData {
    /// The name used to edit this suffix, even when its target depends on a binding.
    pub id: Arc<str>,
    pub key: Arc<str>,
    pub desc: Option<Arc<str>>,
    pub action: ItemAction,
    pub detail: u8,
    pub stay: bool,
    pub when: Option<Condition>,
    pub inapt: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupData {
    pub title: Arc<str>,
    pub when: Option<Condition>,
    pub inapt: Option<Arc<str>>,
    pub items: Vec<ItemData>,
}

#[derive(Default)]
struct CheckedData(FxHashMap<Arc<str>, MenuData>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuData {
    pub name: Arc<str>,
    /// The Lua file that supplies the default keys.
    pub source: Arc<str>,
    pub title: Arc<str>,
    pub detail: u8,
    pub value: Vec<Arc<str>>,
    pub arguments_when: Option<Condition>,
    pub switches: Vec<Switch>,
    /// Each (argument, option) pair overrides the saved switch value when the menu opens.
    pub option_switches: Vec<(Arc<str>, Arc<str>)>,
    pub options: Vec<MenuOption>,
    pub groups: Vec<GroupData>,
    pub unedited: Option<(Vec<Switch>, Vec<MenuOption>)>,
    /// Missing submenus linked by edits. Omit their entries so the parent can still open.
    pub left_out: Vec<Arc<str>>,
}

impl MenuData {
    fn names_branch(&self) -> bool {
        let named = |s: &str| s.contains("{branch}");
        named(&self.title)
            || self
                .groups
                .iter()
                .any(|g| named(&g.title) || g.items.iter().any(|i| i.desc.as_deref().is_some_and(named)))
    }

    fn needs_repository(&self) -> bool {
        self.needs_config() || self.conditions().any(|w| matches!(w, When::Module(_)))
    }

    fn needs_config(&self) -> bool {
        let template = |s: &str| s.contains('{');
        template(&self.title)
            || self.arguments_when.as_ref().is_some_and(Condition::needs_config)
            || self.groups.iter().any(|g| {
                template(&g.title)
                    || g.when.as_ref().is_some_and(Condition::needs_config)
                    || g.items.iter().any(|i| {
                        i.desc.as_deref().is_some_and(template)
                            || i.when.as_ref().is_some_and(Condition::needs_config)
                            || matches!(i.action, ItemAction::Variable(_))
                    })
            })
    }

    fn conditions(&self) -> impl Iterator<Item = When> + '_ {
        self.arguments_when
            .iter()
            .chain(self.groups.iter().flat_map(|g| {
                g.when
                    .iter()
                    .chain(g.items.iter().filter_map(|i| i.when.as_ref()))
            }))
            .filter_map(|c| match c {
                Condition::Git(w, _) => Some(*w),
                Condition::Predicate(_) => None,
            })
    }

    fn needs_worktrees(&self) -> bool {
        self.conditions().any(|w| matches!(w, When::Worktree(_)))
    }

    fn has_global(&self) -> bool {
        self.groups
            .iter()
            .flat_map(|g| &g.items)
            .any(|i| matches!(&i.action, ItemAction::Variable(v) if v.global))
    }

    fn submenus(&self) -> impl Iterator<Item = &Arc<str>> {
        self.groups
            .iter()
            .flat_map(|g| &g.items)
            .filter_map(|i| match &i.action {
                ItemAction::Menu(name) => Some(name),
                _ => None,
            })
    }
}

fn nth(t: &Table, i: usize) -> mlua::Result<Option<Arc<str>>> {
    Ok(t.raw_get::<Option<String>>(i)?.map(Arc::from))
}

fn required(t: &Table, i: usize, what: &str) -> mlua::Result<Arc<str>> {
    nth(t, i)?.ok_or_else(|| mlua::Error::runtime(format!("a menu {what} needs entry {i}")))
}

fn detail(t: &Table) -> mlua::Result<u8> {
    Ok(t.get::<Option<u8>>("detail")?.unwrap_or(DEFAULT_DETAIL))
}

fn when(t: &Table, field: &str) -> mlua::Result<Option<Condition>> {
    Ok(t.get::<Option<String>>(field)?
        .map(|name| Condition::named(&name)))
}

/// Reject key predicates here because this condition only runs at generation time.
fn git_when(t: &Table, field: &str) -> mlua::Result<Option<Condition>> {
    match when(t, field)? {
        Some(Condition::Predicate(name)) => Err(mlua::Error::runtime(format!(
            "`{field}` takes a git condition; `{name}` is none"
        ))),
        cond => Ok(cond),
    }
}

/// Git conditions can hide an item with `when` but can't disable it at draw time.
fn inapt(t: &Table) -> mlua::Result<Option<Arc<str>>> {
    match t.get::<Option<String>>("inapt")? {
        Some(name) if Condition::is_git(&name) => Err(mlua::Error::runtime(format!(
            "`inapt` takes a key predicate; `{name}` is a git condition, which `when` takes"
        ))),
        name => Ok(name.map(Arc::from)),
    }
}

fn strings(t: &Table, field: &str) -> mlua::Result<Vec<Arc<str>>> {
    Ok(t.get::<Option<Vec<String>>>(field)?
        .unwrap_or_default()
        .into_iter()
        .map(Arc::from)
        .collect())
}

fn switch(t: &Table) -> mlua::Result<Switch> {
    let arg = required(t, 2, "switch")?;
    Ok(Switch {
        id: t
            .get::<Option<String>>("id")?
            .map_or_else(|| Arc::clone(&arg), Arc::from),
        key: required(t, 1, "switch")?,
        arg,
        stored_as: t.get::<Option<String>>("stored_as")?.map(Arc::from),
        exclusive: t.get::<Option<String>>("exclusive")?.map(Arc::from),
        desc: required(t, 3, "switch")?,
        detail: detail(t)?,
    })
}

fn option_switch(t: &Table) -> mlua::Result<Option<(Arc<str>, Arc<str>)>> {
    let Some(option) = t.get::<Option<String>>("option")? else {
        return Ok(None);
    };
    Ok(Some((required(t, 2, "switch")?, Arc::from(option))))
}

fn option(t: &Table) -> mlua::Result<MenuOption> {
    let flag = |name: &str| t.get::<Option<bool>>(name).map(|b| b.unwrap_or(false));
    let (switches, choices) = (strings(t, "switches")?, strings(t, "choices")?);
    let kind = OptionKind::of(flag("attached")?, flag("files")?, &switches, &choices)
        .map_err(mlua::Error::runtime)?;
    let key = required(t, 1, "option")?;
    // An option of switches has no argument of its own: its flags are its choices.
    let (arg, desc, choices) = if kind == OptionKind::Switches {
        (Arc::from(""), required(t, 2, "option")?, switches)
    } else {
        (required(t, 2, "option")?, required(t, 3, "option")?, choices)
    };
    Ok(MenuOption {
        id: t
            .get::<Option<String>>("id")?
            .map_or_else(|| Arc::clone(&arg), Arc::from),
        key,
        arg,
        desc,
        choices,
        source: t.get::<Option<String>>("source")?.map(Arc::from),
        exclusive: t.get::<Option<String>>("exclusive")?.map(Arc::from),
        multi: flag("multi")?,
        kind,
        detail: detail(t)?,
    })
}

fn variable(t: &Table) -> mlua::Result<Variable> {
    let config: String = t.get("config")?;
    let choices = strings(t, "choices")?;
    let flag = |name: &str| t.get::<Option<bool>>(name).map(|b| b.unwrap_or(false));
    let kind = if !choices.is_empty() {
        VariableKind::Choices(choices)
    } else if flag("remotes")? {
        VariableKind::Remotes
    } else if flag("upstream")? {
        VariableKind::Upstream
    } else if flag("read")? {
        VariableKind::Read {
            multi: flag("multi")?,
        }
    } else {
        return Err(mlua::Error::runtime(format!(
            "variable `{config}` needs choices, remotes, read or upstream"
        )));
    };
    Ok(Variable {
        config: Arc::from(config),
        kind,
        fallback: t.get::<Option<String>>("fallback")?.map(Arc::from),
        default: t.get::<Option<String>>("default")?.map(Arc::from),
        global: flag("global")?,
    })
}

fn item(t: &Table) -> mlua::Result<ItemData> {
    let key = required(t, 1, "suffix")?;
    let action = if let Some(command) = key.strip_prefix(r"\[").and_then(|s| s.strip_suffix(']')) {
        ItemAction::Shortcut {
            command: Arc::from(command),
            fallback: t.get::<Option<String>>("fallback")?.map(Arc::from),
        }
    } else if let Some(command) = t.get::<Option<String>>("command")? {
        ItemAction::Command(Arc::from(command))
    } else if let Some(menu) = t.get::<Option<String>>("menu")? {
        ItemAction::Menu(Arc::from(menu))
    } else if let Some(bound) = t.get::<Option<String>>("binding")? {
        ItemAction::Binding(Arc::from(bound))
    } else if let Some(var) = t.get::<Option<Table>>("variable")? {
        ItemAction::Variable(variable(&var)?)
    } else {
        return Err(mlua::Error::runtime(format!(
            "suffix `{key}` needs a command, a menu, a binding or a variable"
        )));
    };
    let is_variable = matches!(action, ItemAction::Variable(_));
    let desc = nth(t, 2)?;
    if desc.is_none() && !is_variable {
        return Err(mlua::Error::runtime(format!(
            "suffix `{key}` needs a description"
        )));
    }
    let id = t
        .get::<Option<String>>("id")?
        .map(Arc::from)
        .unwrap_or_else(|| match &action {
            ItemAction::Command(name)
            | ItemAction::Menu(name)
            | ItemAction::Shortcut { command: name, .. } => Arc::clone(name),
            ItemAction::Binding(_) | ItemAction::Variable(_) => Arc::from(""),
        });
    Ok(ItemData {
        id,
        key,
        desc,
        action,
        detail: detail(t)?,
        stay: is_variable || t.get::<Option<bool>>("stay")?.unwrap_or(false),
        when: when(t, "when")?,
        inapt: inapt(t)?,
    })
}

fn entries<T>(t: &Table, field: &str, parse: impl Fn(&Table) -> mlua::Result<T>) -> mlua::Result<Vec<T>> {
    match t.get::<Option<Table>>(field)? {
        Some(list) => list.sequence_values::<Table>().map(|e| parse(&e?)).collect(),
        None => Ok(Vec::new()),
    }
}

fn group(t: &Table) -> mlua::Result<GroupData> {
    Ok(GroupData {
        title: Arc::from(t.get::<Option<String>>("title")?.unwrap_or_default()),
        when: when(t, "when")?,
        inapt: inapt(t)?,
        items: t
            .sequence_values::<Table>()
            .map(|s| item(&s?))
            .collect::<mlua::Result<_>>()?,
    })
}

pub fn parse_menu(name: &str, t: &Table) -> mlua::Result<MenuData> {
    Ok(MenuData {
        name: Arc::from(name),
        source: Arc::from(
            t.get::<Option<String>>("source")?
                .unwrap_or_else(|| MODULE.to_owned()),
        ),
        title: Arc::from(
            t.get::<Option<String>>("title")?
                .unwrap_or_else(|| name.to_owned()),
        ),
        detail: t.get::<Option<u8>>("detail")?.unwrap_or(DEFAULT_DETAIL),
        value: strings(t, "value")?,
        arguments_when: git_when(t, "arguments_when")?,
        switches: entries(t, "switches", switch)?,
        option_switches: entries(t, "switches", option_switch)?
            .into_iter()
            .flatten()
            .collect(),
        options: entries(t, "options", option)?,
        groups: entries(t, "groups", group)?,
        unedited: None,
        left_out: Vec::new(),
    })
}

fn with_menus<R>(core: &AsyncCx, read: impl FnOnce(&Table) -> mlua::Result<R>) -> Result<R, CmdError> {
    let vm = Vm::of(core).ok_or_else(|| CmdError::user("Lua is not running"))?;
    let interrupt = Arc::clone(&core.services().interrupt);
    let _busy = interrupt.busy();
    let guard = vm.enter(core);
    let result = vm
        .lua()
        .load(format!("return require('{MODULE}')"))
        .set_name("@ned/git/menus")
        .eval::<Table>()
        .and_then(|menus| read(&menus));
    drop(guard);
    result.map_err(|err| CmdError::user(format!("Git menus: {err}")))
}

pub fn read_menu(core: &AsyncCx, name: &str) -> Result<Option<MenuData>, CmdError> {
    learn_switches(core)?;
    let raw = read_data(core, Some(name))?.pop();
    Ok(core.update(|cx| raw.map(|data| data.prepared(cx.editor())))?)
}

/// Reads raw data before filtering by repository state. Export needs even mutually exclusive rows.
fn read_data(core: &AsyncCx, name: Option<&str>) -> Result<Vec<MenuData>, CmdError> {
    with_menus(core, |menus| {
        if let Some(name) = name {
            return menus
                .get::<Option<Table>>(name)?
                .map(|t| parse_menu(name, &t))
                .into_iter()
                .collect();
        }
        menus
            .pairs::<String, Table>()
            .map(|pair| pair.and_then(|(name, t)| parse_menu(&name, &t)))
            .collect()
    })
}

fn open_submenu<'a>(
    core: &'a AsyncCx,
    inv: &'a Invocation,
    name: &'a str,
) -> LocalBoxFuture<'a, Result<bool, CmdError>> {
    Box::pin(async move {
        if !is_git_menu(name) {
            return Ok(false);
        }
        // A child built with another repository context or linked later needs rebuilding.
        let prepared = core.read(|r| {
            let ed = r.editor();
            let Some(generated) = ed.ext.get::<Generated>() else {
                return false;
            };
            let reading = |name: &str| generated.built.get(name).map(|(_, ctx)| ctx);
            menu::top(ed)
                .and_then(|parent| reading(&parent.spec.name))
                .zip(reading(name))
                .is_some_and(|(parent, child)| Rc::ptr_eq(parent, child))
        })?;
        if prepared {
            core.update(|cx| menu::engine::open_with(cx, name, crate::arguments::init_submenu))??;
            return Ok(true);
        }
        if !with_menus(core, |menus| menus.contains_key(name))? {
            crate::commit::ensure_menus(core)?;
            return Ok(false);
        }
        open(core, inv, name).await?;
        Ok(true)
    })
}

pub(crate) fn is_git_menu(name: &str) -> bool {
    name.starts_with("git.") || name == "dir.git"
}

fn templates(core: &AsyncCx, name: Option<&str>) -> Result<Vec<MenuSpec>, CmdError> {
    if name.is_some_and(|n| !is_git_menu(n)) {
        return Ok(Vec::new());
    }
    let data = read_data(core, name)?;
    if name.is_none() || data.is_empty() {
        crate::commit::ensure_menus(core)?;
    }
    Ok(core.read(|r| data.iter().map(|d| d.template(r.editor())).collect())?)
}

fn edits_changed(cx: &mut Cx<'_>, name: &str) {
    let built = cx
        .editor()
        .ext
        .get::<Generated>()
        .and_then(|g| g.built.get(name).cloned());
    let Some((data, ctx)) = built else {
        return;
    };
    if let Err(error) = install_data(cx, &data, &ctx) {
        cx.editor().message(error.to_string());
        return;
    }
    menu::engine::refresh_open(cx, name);
}

impl ItemData {
    fn template(&self, ed: &Editor) -> Suffix {
        let action = match &self.action {
            ItemAction::Command(name) | ItemAction::Shortcut { command: name, .. } => {
                SuffixAction::Command(Arc::clone(name))
            }
            ItemAction::Menu(name) => SuffixAction::Menu(Arc::clone(name)),
            ItemAction::Binding(key) => bound_command(ed, MODE_MAP, key)
                .map(SuffixAction::Command)
                .unwrap_or_else(|| not_available(key)),
            ItemAction::Variable(_) => SuffixAction::Command(Arc::from(VARIABLE_COMMAND)),
        };
        let desc = match &self.action {
            ItemAction::Variable(var) => Arc::clone(&var.config),
            _ => self.desc.clone().unwrap_or_default(),
        };
        Suffix {
            id: Arc::clone(&self.id),
            key: Arc::clone(&self.key),
            desc,
            action,
            detail: self.detail,
            stay: self.stay,
            when: Condition::predicate(self.when.as_ref()),
            inapt: None,
        }
    }

    // Keep a variable or map lookup live when a scheme repeats the command it resolved to.
    fn from_suffix(ed: &Editor, mut s: Suffix, original: Option<Self>) -> Option<Self> {
        let mut action = match &s.action {
            SuffixAction::Command(name) => ItemAction::Command(Arc::clone(name)),
            SuffixAction::Menu(name) => ItemAction::Menu(Arc::clone(name)),
            SuffixAction::Call(_) => original.as_ref()?.action.clone(),
        };
        let mut desc = Some(s.desc);
        let mut when = None;
        let mut inapt = None;
        if let Some(old) = original {
            when = old.when;
            inapt = old.inapt;
            match (&old.action, &action) {
                (ItemAction::Variable(var), ItemAction::Command(cmd)) if &**cmd == VARIABLE_COMMAND => {
                    if desc.as_ref() == Some(&var.config) {
                        desc = None;
                    }
                    action = old.action;
                }
                (ItemAction::Binding(key), ItemAction::Command(cmd))
                    if bound_command(ed, MODE_MAP, key).as_ref() == Some(cmd) =>
                {
                    action = old.action;
                }
                (ItemAction::Shortcut { command, fallback }, _) => {
                    // An export keeps the command reference. If an edit replaces just the key
                    // or the action, resolve the other half from the current Git bindings.
                    let resolve = || shortcut(&mut buffer_keys(ed), command, fallback.as_ref());
                    let same_command = matches!(&action, ItemAction::Command(cmd) if cmd == command);
                    if s.key == old.key && same_command {
                        action = old.action;
                    } else if s.key == old.key {
                        s.key = resolve()?.0.into();
                    } else if same_command && let Some((_, name)) = resolve() {
                        action = ItemAction::Command(Arc::clone(name));
                    }
                }
                _ => {}
            }
        }
        Some(Self {
            id: s.id,
            key: s.key,
            desc,
            action,
            detail: s.detail,
            stay: s.stay,
            when,
            inapt,
        })
    }
}

impl MenuData {
    /// Edits see all rows. Opposite Git conditions let two rows share a key.
    fn template(&self, ed: &Editor) -> MenuSpec {
        let mut spec = MenuSpec::new(&self.name, &self.title);
        spec.source = Arc::clone(&self.source);
        spec.detail = self.detail;
        spec.omits_hidden = true;
        spec.keeps_conditions = true;
        spec.switches.clone_from(&self.switches);
        spec.options.clone_from(&self.options);
        spec.groups = self
            .groups
            .iter()
            .map(|g| Group {
                title: Arc::clone(&g.title),
                when: Condition::predicate(g.when.as_ref()),
                inapt: None,
                suffixes: g.items.iter().map(|i| i.template(ed)).collect(),
            })
            .collect();
        let gated: Vec<(&Arc<str>, Vec<_>)> = self
            .groups
            .iter()
            .flat_map(|g| g.items.iter().map(move |i| (g, i)))
            .map(|(g, i)| {
                let git: Vec<(When, bool)> = [g.when.as_ref(), i.when.as_ref()]
                    .into_iter()
                    .flatten()
                    .filter_map(|c| match c {
                        Condition::Git(w, negated) => Some((*w, *negated)),
                        Condition::Predicate(_) => None,
                    })
                    .collect();
                (&i.id, git)
            })
            .filter(|(_, git)| !git.is_empty())
            .collect();
        for (n, (a, of_a)) in gated.iter().enumerate() {
            for (b, of_b) in &gated[n + 1..] {
                if of_a
                    .iter()
                    .any(|(w, x)| of_b.iter().any(|(v, y)| w == v && x != y))
                {
                    spec.apart.push((Arc::clone(a), Arc::clone(b)));
                }
            }
        }
        spec
    }

    fn prepared(self, ed: &mut Editor) -> Self {
        self.prepare_edits(ed);
        self.edited(ed)
    }

    /// Lua can redefine a menu after its edits were checked.
    fn prepare_edits(&self, ed: &mut Editor) {
        if !menu::edit::has_edits(ed, &self.name) {
            return;
        }
        // What a reading adds (edits applied, links left out) is not part of the definition.
        let definition = MenuData {
            unedited: None,
            left_out: Vec::new(),
            ..self.clone()
        };
        let checked = &mut ed.ext.get_or_default::<CheckedData>().0;
        let changed = checked.get(&self.name).is_none_or(|seen| *seen != definition);
        checked.insert(Arc::clone(&self.name), definition);
        if changed {
            menu::edit::recheck_generated(ed, &self.name, |ed| self.template(ed));
        } else {
            menu::edit::prepare_generated(ed, &self.name, |ed| self.template(ed));
        }
    }

    fn edited(mut self, ed: &Editor) -> Self {
        if !menu::edit::applies(ed, &self.name) {
            return self;
        }
        let mut spec = self.template(ed);
        menu::edit::apply(ed, &mut spec);
        self.unedited = Some((self.switches.clone(), self.options.clone()));
        self.detail = spec.detail;
        self.switches = spec.switches;
        self.options = spec.options;
        // An entry an edit moves to another group keeps its variable or map lookup.
        let mut items: FxHashMap<_, _> = self
            .groups
            .iter_mut()
            .flat_map(|g| std::mem::take(&mut g.items))
            .map(|i| (Arc::clone(&i.id), i))
            .collect();
        let left_out = &self.left_out;
        let mut groups = self.groups.into_iter();
        self.groups = spec
            .groups
            .into_iter()
            .map(|group| {
                let mut data = groups.next().unwrap_or_else(|| GroupData {
                    title: group.title,
                    when: None,
                    inapt: None,
                    items: Vec::new(),
                });
                data.items = group
                    .suffixes
                    .into_iter()
                    .filter(|s| !matches!(&s.action, SuffixAction::Menu(m) if left_out.contains(m)))
                    .filter_map(|s| {
                        let original = items.remove(&s.id);
                        ItemData::from_suffix(ed, s, original)
                    })
                    .collect();
                data
            })
            .collect();
        self
    }
}

fn list_menus(core: &AsyncCx) -> Vec<MenuSpec> {
    let _ = crate::commit::ensure_menus(core);
    let Ok(menus) = read_data(core, None) else {
        return Vec::new();
    };
    core.update(|cx| {
        menus
            .into_iter()
            .map(|data| {
                let data = data.prepared(cx.editor());
                listed(cx.editor(), &data)
            })
            .collect()
    })
    .unwrap_or_default()
}

pub fn menu_names(core: &AsyncCx) -> Result<Vec<String>, CmdError> {
    let mut names = with_menus(core, |menus| {
        menus
            .pairs::<String, Table>()
            .map(|pair| pair.map(|(name, _)| name))
            .collect::<mlua::Result<Vec<_>>>()
    })?;
    names.sort();
    Ok(names)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoConfig {
    values: FxHashMap<String, Vec<String>>,
    /// The menu cycles through remotes in configuration order.
    remotes: Vec<String>,
}

impl RepoConfig {
    /// `git config -z --list` emits `key\nvalue\0` or just `key\0` for a valueless boolean.
    pub fn parse(out: &[u8]) -> RepoConfig {
        Self::from_entries(out.split(|b| *b == 0).filter(|e| !e.is_empty()))
    }

    fn from_entries<'a>(entries: impl Iterator<Item = &'a [u8]>) -> Self {
        let mut config = RepoConfig::default();
        for entry in entries {
            let entry = String::from_utf8_lossy(entry);
            let (key, value) = entry.split_once('\n').unwrap_or((&entry, "true"));
            let key = normalize(key);
            if let Some(remote) = remote_of_key(&key)
                && !config.remotes.iter().any(|r| r == remote)
            {
                config.remotes.push(remote.to_owned());
            }
            config.values.entry(key).or_default().push(value.to_owned());
        }
        config
    }

    /// The last value of `key` (git's rule for a single-valued variable).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(&normalize(key))?.last().map(String::as_str)
    }

    pub fn all(&self, key: &str) -> &[String] {
        self.values.get(&normalize(key)).map_or(&[], Vec::as_slice)
    }

    fn labels(&self, key: &str) -> String {
        variable_text(self.all(key))
    }

    pub fn remotes(&self) -> &[String] {
        &self.remotes
    }

    pub fn is_remote(&self, name: &str) -> bool {
        self.remotes.iter().any(|r| r == name)
    }

    /// Without a URL or a remote helper Git can treat the name as a path.
    pub(crate) fn usable(&self, name: &str, direction: Direction) -> bool {
        let has = |key: &str| {
            self.get(&format!("remote.{name}.{key}"))
                .is_some_and(|v| !v.is_empty())
        };
        !name.is_empty() && (has("url") || has("vcs") || (direction == Push && has("pushurl")))
    }

    pub(crate) fn destinations(&self, direction: Direction) -> impl Iterator<Item = &String> {
        self.remotes.iter().filter(move |r| self.usable(r, direction))
    }

    pub(crate) fn primary_fetch_remote(&self) -> Option<&str> {
        self.primary_remote().filter(|r| self.usable(r, Fetch))
    }

    pub(crate) fn primary_remote(&self) -> Option<&str> {
        if let [only] = self.remotes() {
            return Some(only);
        }
        self.get("magit.primaryRemote")
            .into_iter()
            .chain(["upstream", "origin"])
            .find(|name| self.is_remote(name))
    }

    pub(crate) fn sparse_checkout(&self) -> bool {
        self.get("core.sparseCheckout").is_some_and(git_true)
    }

    pub(crate) fn sparse_directories(&self) -> bool {
        !self.sparse_checkout() || self.get("core.sparseCheckoutCone").is_some_and(git_true)
    }

    pub fn set(&mut self, key: &str, values: &[&str]) {
        let key = normalize(key);
        let remote = remote_of_key(&key).map(str::to_owned);
        if values.is_empty() {
            self.values.remove(&key);
        } else {
            self.values
                .insert(key, values.iter().map(|v| (*v).to_owned()).collect());
        }
        let Some(remote) = remote else {
            return;
        };
        if values.is_empty() {
            let remains = self
                .values
                .keys()
                .any(|k| remote_of_key(k) == Some(remote.as_str()));
            if !remains {
                self.remotes.retain(|r| r != &remote);
            }
        } else if !self.is_remote(&remote) {
            self.remotes.push(remote);
        }
    }
}

fn remote_of_key(key: &str) -> Option<&str> {
    let (remote, _) = key.strip_prefix("remote.")?.rsplit_once('.')?;
    (!remote.is_empty()).then_some(remote)
}

/// Only the subsection is case-sensitive (`branch.Main.pushRemote` becomes `branch.Main.pushremote`).
fn normalize(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) if first < last => format!(
            "{}{}{}",
            key[..first].to_ascii_lowercase(),
            &key[first..last],
            key[last..].to_ascii_lowercase()
        ),
        _ => key.to_ascii_lowercase(),
    }
}

pub(crate) async fn read_config(repo: &RepoHandle) -> Result<RepoConfig, CmdError> {
    let out = read_git_bytes(repo, &["config", "-z", "--list"]).await?;
    Ok(RepoConfig::parse(&out))
}

/// The configured name of a submodule may differ from its checkout path.
pub(crate) async fn registered_modules(repo: &RepoHandle) -> Result<FxHashSet<String>, CmdError> {
    let args = ["config", "-z", "--file", ".gitmodules", "--list"];
    let (file, config) = futures_util::try_join!(read_git_bytes(repo, &args), read_config(repo))?;
    Ok(RepoConfig::parse(&file)
        .values
        .into_iter()
        .filter_map(|(key, mut paths)| {
            let name = key.strip_prefix("submodule.")?.strip_suffix(".path")?;
            config.get(&format!("submodule.{name}.url"))?;
            paths.pop()
        })
        .collect())
}

/// Effective settings and the entries that `git config --local` can edit.
pub(crate) async fn read_scoped_config(repo: &RepoHandle) -> Result<(RepoConfig, RepoConfig), CmdError> {
    let bytes = read_git_bytes(repo, &["config", "-z", "--list", "--show-scope", "--show-origin"]).await?;
    let fields: Vec<_> = bytes.split(|b| *b == 0).collect();
    let (entries, _) = fields.as_chunks::<3>();
    let local = entries.iter().filter(|e| e[0] == b"local");
    // Git lists the include directive before its contents, so the first local
    // origin is the repository config, even in a linked worktree.
    let file = local.clone().next().map(|e| e[1]);
    let editable = local.filter(|e| Some(e[1]) == file);
    Ok((
        RepoConfig::from_entries(entries.iter().map(|e| e[2])),
        RepoConfig::from_entries(editable.map(|e| e[2])),
    ))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuContext {
    pub git_buffer: bool,
    pub changes: bool,
    pub no_stashes: bool,
    pub patch_source: bool,
    pub status: bool,
    pub log: bool,
    pub reflog: bool,
    pub file_log: bool,
    pub git_version: Option<GitVersion>,
    pub branch: Option<String>,
    pub other_branch: bool,
    pub sequence: Option<SequenceKind>,
    /// The configuration (empty unless the menu reads the repository).
    pub config: RepoConfig,
    /// Local values for editable settings.
    pub local: RepoConfig,
    /// The global configuration (`git config --global`; read only for a menu with a global variable).
    pub global: RepoConfig,
    pub shallow: bool,
    pub bisecting: bool,
    pub notes_merging: bool,
    pub upstream_checked_out: bool,
    /// Only refs needed for menu descriptions and conditions.
    pub refs: FxHashSet<String>,
    pub modules: Option<Arc<Vec<ModuleStatus>>>,
    pub worktrees: Vec<ned_git::worktree::WorktreeInfo>,
}

impl MenuContext {
    fn editable(&self, global: bool, key: &str, multi: bool) -> Option<String> {
        let config = if global { &self.global } else { &self.local };
        let current = config.get(key)?;
        Some(if multi {
            config.labels(key)
        } else {
            current.to_owned()
        })
    }

    pub(crate) fn scope(&self, global: bool) -> &RepoConfig {
        if global { &self.global } else { &self.config }
    }

    fn scope_mut(&mut self, global: bool) -> &mut RepoConfig {
        if global {
            &mut self.global
        } else {
            &mut self.config
        }
    }

    pub(crate) fn branch_var(&self, name: &str) -> Option<&str> {
        let branch = self.branch.as_deref()?;
        self.config.get(&format!("branch.{branch}.{name}"))
    }

    pub(crate) fn remote(&self) -> Option<&str> {
        if let Some(remote) = self.branch_var("remote").filter(|r| self.config.is_remote(r)) {
            return Some(remote);
        }
        self.config.primary_remote()
    }

    pub(crate) fn fetch_remote(&self) -> Option<&str> {
        self.remote().filter(|r| self.config.usable(r, Fetch))
    }

    pub(crate) fn push_remote(&self) -> Option<&str> {
        self.branch_var("pushRemote")
            .or_else(|| self.config.get("remote.pushDefault"))
    }

    fn push_remote_variable(&self) -> &'static str {
        if self.branch.is_some() {
            "pushRemote"
        } else {
            "pushDefault"
        }
    }

    pub(crate) fn known_push_remote(&self, direction: Direction) -> Option<&str> {
        self.push_remote().filter(|r| self.config.usable(r, direction))
    }

    fn push_target_ref(&self, direction: Direction) -> Option<(String, String)> {
        let remote = self.known_push_remote(direction)?;
        let target = format!("{remote}/{}", self.branch.as_deref()?);
        let full = format!("refs/remotes/{target}");
        Some((target, full))
    }

    fn push_branch(&self) -> Option<String> {
        self.push_target_ref(Push)
            .filter(|(_, full)| self.refs.contains(full))
            .map(|(target, _)| target)
    }

    fn upstream_ref(&self) -> Option<String> {
        let remote = self.branch_var("remote")?;
        let short = self.branch_var("merge")?.strip_prefix("refs/heads/")?;
        if remote == "." {
            Some(format!("refs/heads/{short}"))
        } else {
            self.config
                .is_remote(remote)
                .then(|| format!("refs/remotes/{remote}/{short}"))
        }
    }

    pub(crate) fn upstream_target(&self) -> Option<String> {
        self.upstream_ref().filter(|full| self.refs.contains(full))
    }

    pub(crate) fn upstream_branch(&self) -> Option<String> {
        let full = self.upstream_target()?;
        let short = full
            .strip_prefix("refs/remotes/")
            .or_else(|| full.strip_prefix("refs/heads/"))?;
        Some(short.to_owned())
    }

    /// The fetch can create a missing tracking ref. Only the local destination must exist and be free.
    pub(crate) fn upstreams(&self) -> Option<(String, String)> {
        let (local, remote, merge) = remote::upstreams(self)?;
        if self.upstream_checked_out || self.upstream_target().is_none() {
            return None;
        }
        let branch = merge.strip_prefix("refs/heads/").unwrap_or(merge);
        Some((local.to_owned(), format!("{remote}/{branch}")))
    }

    fn unnamed_upstream(&self) -> Option<(&str, &str)> {
        let (remote, merge) = (self.branch_var("remote")?, self.branch_var("merge")?);
        let path = ["/", "./", "../", "\\\\", ".\\", "..\\"]
            .iter()
            .any(|p| remote.starts_with(p));
        // URLs and scp-style destinations have a colon before the first slash.
        let address = remote
            .split_once(':')
            .is_some_and(|(host, rest)| !host.is_empty() && !host.contains('/') && !rest.is_empty());
        ((path || address) && merge.starts_with("refs/")).then_some((remote, merge))
    }

    /// A configured remote and merge ref need not exist as a branch yet.
    pub(crate) fn valid_upstream(&self, direction: Direction) -> Option<(&str, &str)> {
        let (remote, merge) = (self.branch_var("remote")?, self.branch_var("merge")?);
        ((remote == "." || self.config.usable(remote, direction)) && merge.starts_with("refs/"))
            .then_some((remote, merge))
            .or_else(|| self.unnamed_upstream())
    }

    fn upstream_configured(&self) -> bool {
        self.branch_var("remote").is_some() || self.branch_var("merge").is_some()
    }

    fn fetch_push_remote(&self) -> String {
        let variable = self.push_remote_variable();
        match self.push_remote() {
            Some(remote) if self.config.usable(remote, Fetch) => remote.to_owned(),
            Some(_) => format!("{variable}, replacing invalid"),
            None => format!("{variable}, setting that"),
        }
    }

    fn push_target(&self) -> String {
        if let Some(target) = self.push_branch() {
            return target;
        }
        let variable = self.push_remote_variable();
        match (self.push_target_ref(Push), self.push_remote()) {
            (Some((target, _)), _) => format!("{target}, creating it"),
            (None, Some(_)) => format!("{variable}, replacing invalid"),
            (None, None) => format!("{variable}, setting that"),
        }
    }

    fn pull_target(&self) -> String {
        self.push_target_ref(Fetch)
            .map(|(target, _)| target)
            .unwrap_or_else(|| self.fetch_push_remote())
    }

    fn upstream_push(&self) -> String {
        if let Some((remote, merge)) = self.valid_upstream(Push) {
            if let Some(upstream) = self.upstream_branch() {
                return upstream;
            }
            if self.unnamed_upstream().is_some() {
                return format!("{remote} as {merge}");
            }
            return format!("{remote} creating {merge}");
        }
        if self.upstream_configured() {
            "@{upstream}, creating it and replacing invalid".to_owned()
        } else {
            "@{upstream}, creating it".to_owned()
        }
    }

    fn upstream_pull(&self) -> String {
        if let Some((remote, merge)) = self.valid_upstream(Fetch) {
            return self
                .upstream_branch()
                .unwrap_or_else(|| format!("{merge} of {remote}"));
        }
        let how = if self.upstream_configured() {
            "replacing invalid"
        } else {
            "setting that"
        };
        format!("@{{upstream}}, {how}")
    }

    fn named_refs(&self) -> Vec<String> {
        let mut refs = Vec::new();
        if let Some((_, full)) = self.push_target_ref(Push) {
            refs.push(full);
        }
        if let Some(upstream) = self.upstream_ref().filter(|u| !refs.contains(u)) {
            refs.push(upstream);
        }
        refs
    }

    fn placeholder(&self, name: &str) -> Option<String> {
        Some(match name {
            "branch" => self.branch.clone().unwrap_or_else(|| "HEAD".to_owned()),
            "remote" => self.remote().unwrap_or_default().to_owned(),
            "push_remote" => self.fetch_push_remote(),
            "push_target" => self.push_target(),
            "pull_target" => self.pull_target(),
            "upstream_push" => self.upstream_push(),
            "upstream_pull" => self.upstream_pull(),
            "local_upstream" => self.upstreams()?.0,
            "upstream_upstream" => self.upstreams()?.1,
            _ => return None,
        })
    }

    /// Preserve Git selectors such as `@{upstream}` when expanding placeholders.
    pub fn expand(&self, template: &str) -> String {
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let (before, after) = rest.split_at(open);
            out.push_str(before);
            let value = after
                .find('}')
                .and_then(|close| Some((self.placeholder(&after[1..close])?, close)));
            match value {
                Some((value, close)) => {
                    out.push_str(&value);
                    rest = &after[close + 1..];
                }
                None => {
                    out.push('{');
                    rest = &after[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }
}

/// Read the branch directly because the snapshot may predate a recent checkout.
pub(crate) async fn read_repository(repo: &RepoHandle, ctx: &mut MenuContext, refs: bool) -> CmdResult {
    let (config, head) = futures_util::join!(read_scoped_config(repo), crate::branch::head_branch(repo));
    (ctx.config, ctx.local) = config?;
    ctx.git_version = repo.cached_git_version();
    ctx.branch = head?;
    ctx.refs.clear();
    ctx.upstream_checked_out = false;
    let named = if refs { ctx.named_refs() } else { Vec::new() };
    if named.is_empty() {
        return Ok(());
    }
    let format = if remote::upstreams(ctx).is_some() {
        "--format=%(if)%(worktreepath)%(then)*%(end)%(refname)"
    } else {
        "--format=%(refname)"
    };
    let mut args = vec!["for-each-ref", format];
    args.extend(named.iter().map(String::as_str));
    let out = read_git(repo, &args).await?;
    for line in out.lines() {
        let name = line.strip_prefix('*').unwrap_or(line);
        if named.iter().any(|n| n == name) {
            ctx.upstream_checked_out |= line.starts_with("*refs/heads/");
            ctx.refs.insert(name.to_owned());
        }
    }
    Ok(())
}

async fn read_states(
    core: &AsyncCx,
    repo: &RepoHandle,
    ctx: &mut MenuContext,
    menus: &[Rc<MenuData>],
) -> CmdResult {
    let global = menus.iter().any(|m| m.has_global());
    let vfs = Arc::clone(&core.services().vfs);
    let git_dir = &repo.paths().git_dir;
    let bisect_log = git_dir.join("BISECT_LOG");
    let global_config = async {
        if !global {
            return RepoConfig::default();
        }
        let read = GitInvocation::read(["config", "--global", "-z", "--list"]);
        match repo.run(read, CancelToken::detached()).await {
            Ok(out) if out.success() => RepoConfig::parse(&out.stdout),
            // A missing global config file is normal.
            _ => RepoConfig::default(),
        }
    };
    let uses = |when| menus.iter().flat_map(|m| m.conditions()).any(|w| w == when);
    let shallow = repo.paths().common_dir.join("shallow");
    ctx.modules = repo.snapshot().modules.clone();
    let repository = async {
        if menus.iter().any(|m| m.needs_config()) {
            read_repository(repo, ctx, true).await?;
        }
        CmdResult::Ok(())
    };
    // Local heads sort before remote refs. Two rows suffice for another head or a remote past HEAD.
    let sample = async |needed: bool, prefixes: &[&str]| {
        if !needed {
            return Ok(String::new());
        }
        let mut args = vec!["for-each-ref", "--count=2", "--format=%(refname)"];
        args.extend_from_slice(prefixes);
        read_git(repo, &args).await
    };
    let branches = uses(When::OtherBranch)
        || uses(When::PullUpstream)
        || uses(When::LocalBranches)
        || uses(When::Branches);
    let (repository, bisecting, notes_merging, is_shallow, config, branches, shelves, tags, notes_refs) = futures_util::join!(
        repository,
        async { uses(When::Bisecting) && vfs.stat(&bisect_log).await.is_ok() },
        async {
            // Deleting the last conflict file resolves it. The merge itself still needs finishing.
            let partial = "NOTES_MERGE_PARTIAL";
            let args = ["rev-parse", "--verify", "-q", "--symbolic-full-name", partial];
            uses(When::NotesMerging) && read_git(repo, &args).await.is_ok_and(|r| r.trim() == partial)
        },
        async { uses(When::Shallow) && vfs.stat(&shallow).await.is_ok() },
        global_config,
        sample(branches, &["refs/heads/", "refs/remotes/"]),
        sample(uses(When::Shelved), &["refs/shelved/"]),
        sample(uses(When::TagRefs), &["refs/tags/"]),
        sample(uses(When::NotesRefs), &["refs/notes/"]),
    );
    repository?;
    let branches = branches?;
    ctx.other_branch = branches
        .lines()
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .any(|name| Some(name) != ctx.branch.as_deref());
    ctx.refs.extend(branches.lines().map(str::to_owned));
    for refs in [shelves?, tags?, notes_refs?] {
        ctx.refs.extend(refs.lines().map(str::to_owned));
    }
    ctx.bisecting = bisecting;
    ctx.notes_merging = notes_merging;
    ctx.shallow = is_shallow;
    ctx.global = config;
    if menus.iter().flat_map(|m| m.conditions()).any(|w| {
        matches!(
            w,
            When::Rebasing
                | When::InteractiveRebase
                | When::InProgress
                | When::Merging
                | When::CherryPicking
                | When::Reverting
                | When::Sequencing
                | When::AmInProgress
                | When::Bisecting
        )
    }) {
        ctx.sequence = crate::rebase::sequence_kind(repo).await?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundVariable {
    pub key: String,
    pub config: String,
    pub kind: VariableKind,
    pub global: bool,
}

#[derive(Default)]
struct Generated {
    units: FxHashMap<Arc<str>, UnitId>,
    variables: FxHashMap<Arc<str>, Vec<BoundVariable>>,
    context: Option<Rc<MenuContext>>,
    /// Keep the unedited data and original context to rebuild a menu when its edits change.
    built: FxHashMap<Arc<str>, (Rc<MenuData>, Rc<MenuContext>)>,
    switches_learned: bool,
}

/// Learn switch ownership before validating edits so switches can't move to unrelated commands.
fn learn_switches(core: &AsyncCx) -> CmdResult {
    let first = core.update(|cx| {
        let generated = cx.editor().ext.get_or_default::<Generated>();
        !std::mem::replace(&mut generated.switches_learned, true)
    })?;
    if !first {
        return Ok(());
    }
    // Defer errors until opening so other menus can still register their switches.
    let _ = crate::commit::ensure_menus(core);
    let data: Vec<_> = with_menus(core, |menus| {
        Ok(menus
            .pairs::<String, Table>()
            .filter_map(|pair| pair.and_then(|(name, t)| parse_menu(&name, &t)).ok())
            .collect())
    })?;
    core.update(|cx| {
        let ed = cx.editor();
        for menu in &data {
            let spec = Rc::new(menu.template(ed));
            menu::edit::learn(ed, &spec);
        }
    })?;
    Ok(())
}

/// A submenu may have a newer context. Previews must use the context of the menu on top.
pub(crate) fn shown_context(ed: &Editor) -> Option<&MenuContext> {
    let generated = ed.ext.get::<Generated>()?;
    menu::top(ed)
        .and_then(|top| generated.built.get(&top.spec.name))
        .map(|(_, ctx)| &**ctx)
        .or(generated.context.as_deref())
}

/// Capture this before the first await. Reopening the menu replaces its context.
pub(crate) fn pressed_context(ed: &Editor, inv: &Invocation) -> Option<Rc<MenuContext>> {
    let call = menu::engine::invoked(inv)?;
    let (data, ctx) = ed.ext.get::<Generated>()?.built.get(&call.name)?;
    data.needs_repository().then(|| Rc::clone(ctx))
}

fn canonical(key: &str) -> String {
    match SlotKey::parse(key) {
        Ok(SlotKey::Keys(keys)) => keys.to_string(),
        _ => key.to_owned(),
    }
}

/// When an open menu is edited, its own keys shadow the Git bindings it displays.
fn buffer_keys(ed: &Editor) -> KeyNames<'_> {
    let opts = LookupOpts {
        transients: false,
        ..LookupOpts::default()
    };
    KeyNames::with_options(ed, doc_buffer(ed), opts)
}

fn shortcut<'a>(
    names: &mut KeyNames<'_>,
    command: &'a Arc<str>,
    fallback: Option<&'a Arc<str>>,
) -> Option<(String, &'a Arc<str>)> {
    std::iter::once(command)
        .chain(fallback)
        .find_map(|name| Some((names.bound_in(MODE_MAP, name)?, name)))
}

/// Two keys cannot both be menu suffixes if one is a prefix of the other.
fn overlaps(a: &str, b: &str) -> bool {
    fn prefix(a: &str, b: &str) -> bool {
        b.strip_prefix(a)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
    }
    prefix(a, b) || prefix(b, a)
}

fn bound_command(ed: &Editor, map: &str, key: &str) -> Option<Arc<str>> {
    let Ok(SlotKey::Keys(keys)) = SlotKey::parse(key) else {
        return None;
    };
    let [key] = keys.keys() else {
        return None;
    };
    let mut pending = vec![ed.reg.keymaps.id(map)?];
    let mut seen = FxHashSet::default();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let km = ed.reg.keymaps.get(id)?;
        match km.lookup(*key) {
            Some(Binding::Command(call)) => return Some(Arc::clone(&call.name)),
            Some(Binding::When(inner, _)) => {
                if let Binding::Command(call) = inner.as_ref() {
                    return Some(Arc::clone(&call.name));
                }
            }
            Some(Binding::Hide | Binding::Undefined) => return None,
            Some(Binding::Prefix(_)) | None => {}
        }
        pending.extend(km.parents.iter().rev());
    }
    None
}

fn not_available(what: &str) -> SuffixAction {
    let message: Arc<str> = Arc::from(format!("{what} is not available yet"));
    SuffixAction::Call(Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        cx.editor().message(Arc::clone(&message));
        Ok(Value::Nil)
    })))
}

fn command_action(ed: &Editor, name: &Arc<str>) -> SuffixAction {
    if ed.reg.commands.id(name).is_some() {
        SuffixAction::Command(Arc::clone(name))
    } else {
        not_available(name)
    }
}

fn choice_list(values: &[&str], last: Option<String>, current: Option<&str>) -> String {
    let active = match current {
        Some(value) => Some(values.iter().position(|v| *v == value).unwrap_or(values.len())),
        None => last.is_some().then_some(values.len()),
    };
    let entries: Vec<String> = values
        .iter()
        .map(|v| (*v).to_owned())
        .chain(current.filter(|v| !values.contains(v)).map(str::to_owned))
        .chain(last)
        .enumerate()
        .map(|(i, v)| if Some(i) == active { format!("*{v}*") } else { v })
        .collect();
    format!("[{}]", entries.join("|"))
}

fn fallback_entry(var: &Variable, ctx: &MenuContext) -> Option<String> {
    let fallback = var.fallback.as_deref().map(|f| ctx.expand(f));
    match fallback
        .as_deref()
        .and_then(|f| ctx.config.get(f).map(|v| (f, v)))
    {
        Some((name, value)) => Some(format!("{name}:{value}")),
        None => var.default.as_deref().map(|d| format!("default:{d}")),
    }
}

fn variable_choices<'a>(key: &str, choices: &'a [Arc<str>], ctx: &MenuContext) -> Vec<&'a str> {
    choices
        .iter()
        .map(AsRef::as_ref)
        .filter(|value| match (key, *value, ctx.git_version) {
            ("branch.autoSetupMerge", "inherit", Some(v)) => v >= GitVersion::new(2, 35, 0),
            ("branch.autoSetupMerge", "simple", Some(v)) => v >= GitVersion::new(2, 37, 0),
            _ => true,
        })
        .collect()
}

fn choice_value<'a>(key: &str, current: Option<&'a str>) -> Option<&'a str> {
    match (key.ends_with(".rebase"), current) {
        (true, Some("m")) => Some("merges"),
        (true, Some("i")) => Some("interactive"),
        _ => current,
    }
}

fn describe_variable(var: &Variable, ctx: &MenuContext, text: Option<&str>) -> String {
    let key = ctx.expand(&var.config);
    let label = text.map(|s| ctx.expand(s));
    let label = label.as_deref().unwrap_or(&key);
    let config = ctx.scope(var.global);
    let current = config.get(&key);
    let cycling = |values: Vec<&str>| {
        let last = fallback_entry(var, ctx);
        format!(
            "{label} {}",
            choice_list(&values, last, choice_value(&key, current))
        )
    };
    match &var.kind {
        VariableKind::Choices(choices) => cycling(variable_choices(&key, choices, ctx)),
        VariableKind::Remotes => cycling(ctx.config.remotes().iter().map(String::as_str).collect()),
        VariableKind::Read { multi } => {
            let value = ctx.editable(var.global, &key, *multi);
            if !var.global && key.starts_with("remote.") && config.all(&key) != ctx.local.all(&key) {
                let all = config.labels(&key);
                return match value {
                    Some(local) => format!("{label} {all} (local {local})"),
                    None => format!("{label} {all} (inherited)"),
                };
            }
            format!("{label} {}", value.as_deref().unwrap_or("unset"))
        }
        VariableKind::Upstream => {
            let branch = ctx.branch.as_deref().unwrap_or("HEAD");
            let merge = current.map_or_else(|| "unset".to_owned(), |_| config.labels(&key));
            match ctx.branch_var("remote") {
                Some(remote) => format!("{label} {merge}, branch.{branch}.remote {remote}"),
                None => format!("{label} {merge}"),
            }
        }
    }
}

/// Cycling past the last choice unsets the variable so its fallback applies.
pub(crate) fn cycle<'a>(values: &[&'a str], current: Option<&str>) -> Option<&'a str> {
    match current.and_then(|c| values.iter().position(|v| *v == c)) {
        Some(i) => values.get(i + 1).copied(),
        None => values.first().copied(),
    }
}

pub struct Generation {
    pub spec: MenuSpec,
    pub variables: Vec<BoundVariable>,
    reserved: Vec<Arc<str>>,
}

fn expand_desc(item: &ItemData, ctx: &MenuContext) -> String {
    item.desc.as_deref().map(|d| ctx.expand(d)).unwrap_or_default()
}

pub fn generate(ed: &Editor, data: &MenuData, ctx: &MenuContext) -> Generation {
    make(ed, data, ctx, |cond| Condition::keeps(cond, ctx))
}

/// For help, prefer the least conditional action on a shared key.
pub fn listed(ed: &Editor, data: &MenuData) -> MenuSpec {
    // Negated conditions such as `not_merging` describe the usual case.
    let counts =
        |when: &Option<Condition>| usize::from(!matches!(when, None | Some(Condition::Git(_, true))));
    let conditions = |group: &GroupData, item: &ItemData| counts(&group.when) + counts(&item.when);
    let mut fewest: FxHashMap<&str, usize> = FxHashMap::default();
    for group in &data.groups {
        // Detail-zero items can reuse a visible key and mustn't displace it in help.
        for item in group.items.iter().filter(|item| item.detail != 0) {
            let n = conditions(group, item);
            fewest
                .entry(&item.key)
                .and_modify(|least| *least = (*least).min(n))
                .or_insert(n);
        }
    }
    let mut usual = data.clone();
    for group in &mut usual.groups {
        let mut items = std::mem::take(&mut group.items);
        items.retain(|item| {
            fewest
                .get(&*item.key)
                .is_none_or(|&least| conditions(group, item) <= least)
        });
        group.items = items;
    }
    make(ed, &usual, &MenuContext::default(), |_| true).spec
}

fn make(
    ed: &Editor,
    data: &MenuData,
    ctx: &MenuContext,
    keeps: impl Fn(Option<&Condition>) -> bool,
) -> Generation {
    let mut spec = MenuSpec::new(&data.name, &ctx.expand(&data.title));
    spec.subject = ctx
        .branch
        .as_deref()
        .filter(|_| data.names_branch())
        .map(Arc::from);
    spec.source = Arc::clone(&data.source);
    spec.detail = data.detail;
    spec.value.clone_from(&data.value);
    spec.exclusive_switches = crate::arguments::exclusive_switches(&data.name);
    spec.literal_values = &["--push-option="];
    spec.overrides = crate::arguments::overrides(&data.name);
    spec.init =
        data.option_switches
            .iter()
            .map(|(arg, option)| {
                let on = ed.reg.options.id(option).is_some_and(|id| {
                    ned_core::option::store::value(ed, id, None, None).as_bool() == Some(true)
                });
                (Arc::clone(arg), on)
            })
            .collect();
    // Detail 0 never shows, so its keys may repeat others'.
    let shows_arguments = keeps(data.arguments_when.as_ref());
    if shows_arguments {
        spec.switches = data.switches.iter().filter(|s| s.detail != 0).cloned().collect();
        spec.options = data.options.iter().filter(|o| o.detail != 0).cloned().collect();
    }
    let log_refresh = &*data.name == crate::log::LOG_REFRESH_MENU;
    if log_refresh {
        // A file log can explicitly stop following renames. Other views leave that choice alone.
        spec.inherited_switches = &[("--follow", "--no-follow")];
    }
    let refresh = ctx.git_buffer && log_refresh;
    if refresh {
        let log = crate::log::focused_spec(ed);
        let single = ctx.file_log
            || log
                .as_ref()
                .is_some_and(|log| log.files.len() == 1 && !log.reflog);
        if single && log.is_some_and(|log| log.args.iter().any(|a| a == "--follow")) {
            spec.value.push(Arc::from("--follow"));
        }
        spec.switches.retain(|s| match &*s.arg {
            "--follow" => single,
            "--graph"
            | "--no-color"
            | "--patch"
            | "--stat"
            | "--decorate"
            | "--simplify-by-decoration"
            | "--first-parent"
            | "--reverse"
            | "--sparse"
            | "--dense"
            | "--ancestry-path"
            | "--full-history"
            | "--simplify-merges" => !ctx.reflog,
            _ => true,
        });
        if ctx.reflog {
            spec.options
                .retain(|o| &*o.id != "order" && !matches!(&*o.arg, "-L" | "--graph-lane-limit="));
        }
    }
    // Validate saved arguments against the full definition so temporarily hidden values survive.
    let whole = match &data.unedited {
        Some((switches, options)) => Some((switches, options)),
        None => (!shows_arguments || refresh).then_some((&data.switches, &data.options)),
    };
    if let Some((switches, options)) = whole {
        let mut unedited = MenuSpec::new(&data.name, &data.title);
        unedited.inherited_switches = spec.inherited_switches;
        unedited.overrides = spec.overrides;
        unedited.switches = switches.iter().filter(|s| s.detail != 0).cloned().collect();
        unedited.options = options.iter().filter(|o| o.detail != 0).cloned().collect();
        spec.unedited = Some(Rc::new(unedited));
    }
    let mut variables = Vec::new();
    let mut keys = None;
    let mut reserved = Vec::new();
    for group in &data.groups {
        let active = keeps(group.when.as_ref());
        let mut suffixes: Vec<Suffix> = Vec::new();
        for i in group.items.iter().filter(|i| i.detail != 0) {
            if !active || !keeps(i.when.as_ref()) {
                // A queued suffix for a disabled action must not reach the buffer
                // below the menu (for example, Set directories could stage files).
                if !matches!(i.action, ItemAction::Shortcut { .. }) {
                    reserved.push(Arc::clone(&i.key));
                }
                continue;
            }
            let mut key = Arc::clone(&i.key);
            let (desc, action) = match &i.action {
                ItemAction::Shortcut { command, fallback } => {
                    let names = keys.get_or_insert_with(|| buffer_keys(ed));
                    let Some((shortcut, name)) = shortcut(names, command, fallback.as_ref()) else {
                        continue;
                    };
                    // Keep the menu's own letters usable when a buffer key coincides with one.
                    if spec
                        .keys()
                        .map(|(k, _)| k)
                        .chain(suffixes.iter().map(|s| &s.key))
                        .any(|k| overlaps(k, &shortcut))
                    {
                        continue;
                    }
                    key = shortcut.into();
                    (expand_desc(i, ctx), command_action(ed, name))
                }
                ItemAction::Command(name) => (expand_desc(i, ctx), command_action(ed, name)),
                ItemAction::Menu(name) => (expand_desc(i, ctx), SuffixAction::Menu(Arc::clone(name))),
                ItemAction::Binding(key) => {
                    let desc = expand_desc(i, ctx);
                    let action = match bound_command(ed, MODE_MAP, key) {
                        Some(name) => command_action(ed, &name),
                        None => not_available(&desc),
                    };
                    (desc, action)
                }
                ItemAction::Variable(var) => {
                    variables.push(BoundVariable {
                        key: canonical(&i.key),
                        config: ctx.expand(&var.config),
                        kind: var.kind.clone(),
                        global: var.global,
                    });
                    let action = command_action(ed, &Arc::from(VARIABLE_COMMAND));
                    (describe_variable(var, ctx, i.desc.as_deref()), action)
                }
            };
            suffixes.push(Suffix {
                id: Arc::clone(&i.id),
                key,
                desc: Arc::from(desc),
                action,
                detail: i.detail,
                stay: i.stay,
                when: Condition::predicate(i.when.as_ref()),
                inapt: i.inapt.clone(),
            });
        }
        if !suffixes.is_empty() {
            spec.groups.push(Group {
                title: Arc::from(ctx.expand(&group.title)),
                suffixes,
                when: Condition::predicate(group.when.as_ref()),
                inapt: group.inapt.clone(),
            });
        }
    }
    reserved.retain(|key| !spec.keys().any(|(active, _)| overlaps(active, key)));
    Generation {
        spec,
        variables,
        reserved,
    }
}

fn install_generation(cx: &mut Cx<'_>, generation: Generation) -> CmdResult {
    let name = Arc::clone(&generation.spec.name);
    let previous = cx.editor().ext.get_or_default::<Generated>().units.remove(&name);
    if let Some(unit) = previous {
        ned_core::unit::rollback(cx, unit);
    }
    let ed = cx.editor();
    let unit = ed.units.open(&format!("menu {name}"));
    let mut reg = Registrar::new(ed, unit, OwnerClass::Base);
    let map = format!("menu:{name}");
    let reserved = generation
        .reserved
        .iter()
        .try_for_each(|key| reg.bind(&map, key, Binding::Undefined));
    if let Err(error) = reserved.and_then(|()| menu::engine::define_generated(&mut reg, generation.spec)) {
        ned_core::unit::rollback(cx, unit);
        return Err(CmdError::user(error.to_string()));
    }
    let generated = cx.editor().ext.get_or_default::<Generated>();
    generated.units.insert(Arc::clone(&name), unit);
    generated.variables.insert(name, generation.variables);
    Ok(())
}

/// Lua menus can open Git submenus directly. Leave repository-dependent menus to [`open`].
pub(crate) fn define_ahead(core: &AsyncCx, name: &str) -> CmdResult {
    let menus = read_tree(core, name)?;
    if menus.iter().any(|m| m.needs_repository() || m.needs_worktrees()) {
        return Ok(());
    }
    let ctx = Rc::new(MenuContext::default());
    core.update(|cx| {
        for data in &menus {
            install_data(cx, data, &ctx)?;
        }
        Ok(())
    })?
}

fn install_menus(cx: &mut Cx<'_>, menus: &[Rc<MenuData>], ctx: &MenuContext) -> CmdResult {
    let ctx = Rc::new(ctx.clone());
    cx.editor().ext.get_or_default::<Generated>().context = Some(Rc::clone(&ctx));
    for data in menus {
        install_data(cx, data, &ctx)?;
    }
    Ok(())
}

/// An invalid edit must leave the original menu usable.
fn install_data(cx: &mut Cx<'_>, data: &Rc<MenuData>, ctx: &Rc<MenuContext>) -> CmdResult {
    let ed = cx.editor();
    data.prepare_edits(ed);
    let edited = menu::edit::applies(ed, &data.name).then(|| (**data).clone().edited(ed));
    let generation = generate(ed, edited.as_ref().unwrap_or(data), ctx);
    let installed = match install_generation(cx, generation) {
        Err(error) if edited.is_some() => {
            let message = format!("{error}: menu {} opens without its edits", data.name);
            cx.editor().message(message);
            let generation = generate(cx.editor(), data, ctx);
            install_generation(cx, generation)
        }
        installed => installed,
    };
    cx.editor()
        .ext
        .get_or_default::<Generated>()
        .built
        .insert(Arc::clone(&data.name), (Rc::clone(data), Rc::clone(ctx)));
    installed
}

fn place(cx: &mut Cx<'_>, inv: &Invocation) -> MenuContext {
    let point = sections::point_in(cx, inv).ok();
    let ed = cx.editor();
    let mode = sections::ui_buffer(ed, inv.buffer).map(|m| m.view().mode());
    let status = ned_core::mode::named(ed, STATUS_MODE)
        .is_some_and(|mode| ed.buffers.get(inv.buffer).is_some_and(|b| b.major == mode));
    MenuContext {
        git_buffer: mode.is_some(),
        changes: (mode.is_some_and(status::is_status_mode)
            && point.is_some_and(|(b, p)| crate::apply::has_target(ed, b, p, inv.view)))
            || matches!(
                mode,
                Some(
                    crate::diff_buffer::DIFF_MODE
                        | crate::revision::REVISION_MODE
                        | crate::stash::STASH_MODE
                        | crate::stash::STASHES_MODE
                        | crate::log::LOG_MODE
                        | crate::log::FILE_LOG_MODE
                )
            ),
        no_stashes: point.is_some_and(|(b, p)| crate::stash::empty_at(ed, b, p, inv.view)),
        patch_source: mode.is_some() && crate::patch::shown_source(ed, inv).is_some(),
        status,
        log: crate::log::state_of(ed, inv.buffer).is_some(),
        reflog: mode == Some(crate::log::REFLOG_MODE),
        file_log: mode == Some(crate::log::FILE_LOG_MODE),
        ..Default::default()
    }
}

/// Outside a repository Git still reads the user's and system's settings.
pub(crate) async fn config_in(
    core: &AsyncCx,
    dir: &std::path::Path,
    key: &str,
    cancel: CancelToken,
) -> Result<Option<String>, CmdError> {
    let runner = core.update(sections::service)?.runner(dir);
    let read = GitInvocation::read(["config", "--get", key]);
    let out = runner.run(&read, cancel).await.map_err(sections::git_error)?;
    if out.code() == Some(1) {
        return Ok(None);
    }
    let value = String::from_utf8_lossy(&out.checked("config").map_err(sections::git_error)?.stdout)
        .trim()
        .to_owned();
    Ok((!value.is_empty()).then_some(value))
}

pub(crate) async fn repository(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    core.read(|r| process_buffer::require_idle(r.editor(), inv.buffer))??;
    current_repository(core, inv).await
}

/// Unlike [`repository`], this also works while a write holds the repository busy.
pub(crate) async fn current_repository(core: &AsyncCx, inv: &Invocation) -> Result<RepoHandle, CmdError> {
    status::here(core, inv)
        .await?
        .ok_or_else(|| CmdError::user("Not inside a Git repository"))
}

fn read_tree(core: &AsyncCx, name: &str) -> Result<Vec<Rc<MenuData>>, CmdError> {
    learn_switches(core)?;
    let mut menus: Vec<MenuData> = Vec::new();
    // Each menu to read, with the menu whose edit links to it.
    let mut pending: Vec<(Arc<str>, Option<usize>)> = vec![(Arc::from(name), None)];
    while let Some((next, linked)) = pending.pop() {
        if menus.iter().any(|m| m.name == next) {
            continue;
        }
        let Some(data) = read_data(core, Some(&next))?.pop() else {
            if is_git_menu(&next) {
                crate::commit::ensure_menus(core)?;
            }
            if core.read(|r| {
                menu::engine::spec(r.editor(), &next).is_some()
                    || menu::settings::find(r.editor(), &next).is_some()
            })? {
                continue;
            }
            let Some(parent) = linked.and_then(|i| menus.get_mut(i)) else {
                return Err(CmdError::user(format!("No menu named {next}")));
            };
            let message = format!("menu {}: no menu {next} for its link, left out", parent.name);
            parent.left_out.push(next);
            core.update(|cx| cx.editor().message(message))?;
            continue;
        };
        let at = menus.len();
        let edited = core.update(|cx| {
            let ed = cx.editor();
            data.prepare_edits(ed);
            menu::edit::applies(ed, &data.name).then(|| data.clone().edited(ed))
        })?;
        match &edited {
            Some(edited) => pending.extend(edited.submenus().map(|target| {
                let own = data.submenus().any(|t| t == target);
                (Arc::clone(target), (!own).then_some(at))
            })),
            None => pending.extend(data.submenus().map(|target| (Arc::clone(target), None))),
        }
        menus.push(data);
    }
    Ok(menus.into_iter().map(Rc::new).collect())
}

/// Keep early answers for this picker alone, even during repository discovery.
/// Dropping the asker without opening its prompt discards the answer.
pub(crate) fn lookup_choices<T>(
    core: &AsyncCx,
    inv: &Invocation,
    description: &str,
    load: impl Future<Output = Result<T, CmdError>>,
) -> impl Future<Output = Result<(T, Asker), CmdError>> {
    let load = Box::pin(load);
    async move {
        let quit = core.update(PendingMenuInput::quit_binding)?;
        let notice = format!("{description} ({quit} to cancel)");
        let _activity = RunningActivity::begin_with_notice(core, "git.menu", notice.into())?;
        ned_core::command::lookup::look_up_with_quit(core, inv, Some(&quit), load).await
    }
}

pub(crate) fn read_choices<T>(
    core: &AsyncCx,
    inv: &Invocation,
    input: &PendingMenuInput,
    description: String,
    load: impl Future<Output = Result<T, CmdError>>,
) -> impl Future<Output = Result<T, CmdError>> {
    // The future can contain the entire repository lookup.
    let load = Box::pin(load);
    async move {
        let notice: Arc<str> = format!("{description} ({} to cancel)", input.quit_key()).into();
        let _activity = RunningActivity::begin_with_notice(core, "git.menu", notice)?;
        let value = ned_core::command::cancellable(&inv.cancel, load).await??;
        inv.cancel.check()?;
        Ok(value)
    }
}

pub async fn open(core: &AsyncCx, inv: &Invocation, name: &str) -> CmdResult {
    let menus = read_tree(core, name)?;
    let mut ctx = core.update(|cx| place(cx, inv))?;
    let needs_worktrees = menus.iter().any(|m| m.needs_worktrees());
    let needs_repo = menus.iter().any(|m| m.needs_repository());
    let input = if needs_worktrees || needs_repo {
        let input = core.update(|cx| PendingMenuInput::begin(cx, inv))?;
        let load = async {
            // Dispatch can open outside a repository for Clone and Init even though its submenus use Git.
            let repo = if menus
                .first()
                .is_some_and(|m| m.needs_repository() || m.needs_worktrees())
            {
                current_repository(core, inv).await?
            } else if let Some(repo) = status::here(core, inv).await? {
                repo
            } else {
                return Ok(());
            };
            if needs_repo {
                read_states(core, &repo, &mut ctx, &menus).await?;
            }
            if needs_worktrees {
                ctx.worktrees = repo
                    .read(ned_git::worktree::WorktreesQuery, inv.cancel.clone())
                    .await
                    .map_err(sections::git_error)?;
            }
            Ok::<_, CmdError>(())
        };
        read_choices(core, inv, &input, format!("Reading the {name} menu"), load).await?;
        Some(input)
    } else {
        None
    };
    inv.cancel.check()?;
    core.update(|cx| {
        install_menus(cx, &menus, &ctx)?;
        menu::engine::open_with(cx, name, crate::arguments::init_submenu)?;
        if let Some(input) = input {
            input.opened();
        }
        Ok(())
    })?
}

fn reshow(cx: &mut Cx<'_>, name: &str, depth: usize) -> CmdResult {
    let ed = cx.editor();
    let args = match menu::top(ed) {
        Some(top) if &*top.spec.name == name && menu::engine::depth(ed) == depth => top.args.clone(),
        _ => return Ok(()),
    };
    let focus = menu::focus(ed);
    // Keep the keys in place when the new value needs more space.
    let arranged = menu::top(ed).and_then(|top| top.arrangement().cloned());
    menu::close(cx);
    menu::open(cx, name)?;
    crate::commit::give_args(cx, &args, arranged)?;
    menu::refocus(cx, focus.as_ref());
    Ok(())
}

struct VariableKey {
    name: Arc<str>,
    depth: usize,
    variable: BoundVariable,
}

fn pressed_variable(ed: &Editor, keys: &str) -> Option<VariableKey> {
    let top = menu::top(ed)?;
    let name = Arc::clone(&top.spec.name);
    let variable = ed
        .ext
        .get::<Generated>()?
        .variables
        .get(&name)?
        .iter()
        .find(|v| v.key == keys)?
        .clone();
    Some(VariableKey {
        name,
        depth: menu::engine::depth(ed),
        variable,
    })
}

fn scope_flag(global: bool) -> &'static str {
    if global { "--global" } else { "--local" }
}

async fn config_write(core: &AsyncCx, repo: &RepoHandle, global: bool, args: &[&str]) -> CmdResult {
    let mut argv = vec!["config", scope_flag(global)];
    argv.extend_from_slice(args);
    run_git(core, repo, Classes::CONFIG, &argv).await.map(drop)
}

/// `git config --unset-all` exits with 5 if the key exists only in another scope.
async fn unset_config(core: &AsyncCx, repo: &RepoHandle, global: bool, key: &str) -> CmdResult {
    let set = repo
        .run(
            GitInvocation::read(["config", scope_flag(global), "--get-all", key]),
            CancelToken::detached(),
        )
        .await
        .map_err(sections::git_error)?;
    if !set.success() {
        return Ok(());
    }
    config_write(core, repo, global, &["--unset-all", key]).await
}

pub(crate) async fn write_config(
    core: &AsyncCx,
    repo: &RepoHandle,
    key: &str,
    had: bool,
    values: &[&str],
) -> CmdResult {
    write_scoped(core, repo, false, key, had, values).await
}

async fn write_scoped(
    core: &AsyncCx,
    repo: &RepoHandle,
    global: bool,
    key: &str,
    had: bool,
    values: &[&str],
) -> CmdResult {
    if had {
        unset_config(core, repo, global, key).await?;
    }
    for value in values {
        config_write(core, repo, global, &["--add", key, value]).await?;
    }
    Ok(())
}

fn variable_text(values: &[String]) -> String {
    values
        .iter()
        .map(|v| RepoPath::from(v.as_str()).label().into_owned())
        .collect::<Vec<_>>()
        .join(",")
}

fn variable_values(answer: &str, multi: bool, key: &str) -> Vec<String> {
    if multi {
        let url = key.ends_with(".url") || key.ends_with(".pushurl");
        return literal_fields(answer)
            .map(|v| if url { v } else { v.trim() })
            .filter(|v| !v.is_empty())
            // An edit can remove the last comma while leaving the enclosing quotes.
            .map(|v| match unquote(v.as_bytes()) {
                Some((bytes, used)) if used == v.len() => {
                    String::from_utf8(bytes).unwrap_or_else(|_| v.to_owned())
                }
                _ => v.to_owned(),
            })
            .collect();
    }
    let value = answer.trim();
    if value.is_empty() {
        Vec::new()
    } else {
        vec![value.to_owned()]
    }
}

struct Pressed {
    repo: RepoHandle,
    menus: Vec<Rc<MenuData>>,
    name: Arc<str>,
    depth: usize,
    ctx: MenuContext,
}

impl Pressed {
    fn show(&mut self, cx: &mut Cx<'_>, ctx: MenuContext) -> CmdResult {
        install_menus(cx, &self.menus, &ctx)?;
        self.ctx = ctx;
        reshow(cx, &self.name, self.depth)
    }

    async fn reread(&mut self, core: &AsyncCx) -> CmdResult {
        let mut read = self.ctx.clone();
        read_states(core, &self.repo, &mut read, &self.menus).await?;
        core.update(|cx| self.show(cx, read))?
    }

    /// Menus below this one share its repository, so their previews need the new config too.
    async fn reread_others(&self, core: &AsyncCx) -> CmdResult {
        let readings = core.read(|r| {
            let ed = r.editor();
            let mut readings: Vec<(Rc<MenuContext>, Vec<Rc<MenuData>>)> = Vec::new();
            let Some(generated) = ed.ext.get::<Generated>() else {
                return readings;
            };
            for name in menu::engine::open_names(ed) {
                let Some((data, ctx)) = generated.built.get(&name) else {
                    continue;
                };
                if self.menus.iter().any(|m| m.name == name) || !data.needs_repository() {
                    continue;
                }
                match readings.iter_mut().find(|(read, _)| Rc::ptr_eq(read, ctx)) {
                    Some((_, menus)) => menus.push(Rc::clone(data)),
                    None => readings.push((Rc::clone(ctx), vec![Rc::clone(data)])),
                }
            }
            readings
        })?;
        for (ctx, menus) in readings {
            let mut read = (*ctx).clone();
            read_states(core, &self.repo, &mut read, &menus).await?;
            let read = Rc::new(read);
            core.update(|cx| {
                for data in &menus {
                    install_data(cx, data, &read)?;
                    menu::engine::refresh_open(cx, &data.name);
                }
                Ok::<_, CmdError>(())
            })??;
        }
        Ok(())
    }
}

/// Show the value immediately. The Write lane preserves the order of rapid key presses.
async fn cycle_variable(core: &AsyncCx, pressed: &mut Pressed, var: &BoundVariable) -> CmdResult {
    let current = pressed.ctx.scope(var.global).get(&var.config);
    let next = match &var.kind {
        VariableKind::Choices(choices) => cycle(
            &variable_choices(&var.config, choices, &pressed.ctx),
            choice_value(&var.config, current),
        ),
        VariableKind::Remotes => cycle(
            &pressed
                .ctx
                .config
                .remotes()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            current,
        ),
        VariableKind::Read { .. } | VariableKind::Upstream => None,
    }
    .map(str::to_owned);
    let mut ctx = pressed.ctx.clone();
    ctx.scope_mut(var.global)
        .set(&var.config, next.as_deref().as_slice());
    core.update(|cx| pressed.show(cx, ctx))??;
    let (repo, global) = (&pressed.repo, var.global);
    let written = match next.as_deref() {
        Some(value) => config_write(core, repo, global, &["--replace-all", &var.config, value]).await,
        None => unset_config(core, repo, global, &var.config).await,
    };
    if let Err(err) = written {
        pressed.reread(core).await?;
        return Err(err);
    }
    pressed.reread_others(core).await
}

async fn ask_variable(core: &AsyncCx, inv: &Invocation, pressed: &Pressed, var: &BoundVariable) -> CmdResult {
    let ctx = &pressed.ctx;
    match var.kind {
        VariableKind::Read { multi } => {
            let current = ctx.editable(var.global, &var.config, multi);
            let initial = current.as_deref().unwrap_or_default();
            let answer = read_text(core, inv, &format!("{}: ", var.config), initial, None).await?;
            if answer == initial {
                return Ok(());
            }
            let values = variable_values(&answer, multi, &var.config);
            let values: Vec<&str> = values.iter().map(String::as_str).collect();
            let had = current.is_some();
            write_scoped(core, &pressed.repo, var.global, &var.config, had, &values).await
        }
        VariableKind::Upstream => {
            let branch = ctx
                .branch
                .as_deref()
                .ok_or_else(|| CmdError::user("No branch is checked out"))?;
            if ctx.config.get(&var.config).is_some() {
                crate::branch::unset_upstream(core, &pressed.repo, branch).await
            } else {
                crate::branch::set_upstream(core, inv, &pressed.repo, branch).await
            }
        }
        VariableKind::Choices(_) | VariableKind::Remotes => Ok(()),
    }
}

async fn variable_command(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let keys = inv.keys.to_string();
    let VariableKey {
        name,
        depth,
        variable: var,
    } = core
        .read(|r| pressed_variable(r.editor(), &keys))?
        .ok_or_else(|| CmdError::user("No menu variable on this key"))?;
    if core.update(|cx| menu::engine::take_help(cx, &inv))? {
        let text = format!(
            "{keys}: the git variable {}, set with git config {} (see git.menu_variable)",
            var.config,
            scope_flag(var.global)
        );
        core.update(|cx| cx.editor().message(text))?;
        return Ok(());
    }
    let repo = repository(&core, &inv).await?;
    let menus = read_tree(&core, &name)?;
    let ctx = core
        .read(|r| shown_context(r.editor()).cloned())?
        .ok_or_else(|| CmdError::user("No git menu is open"))?;
    let mut pressed = Pressed {
        repo,
        menus,
        name,
        depth,
        ctx,
    };
    if matches!(var.kind, VariableKind::Choices(_) | VariableKind::Remotes) {
        return cycle_variable(&core, &mut pressed, &var).await;
    }
    let reading = core
        .update(menu::begin_read)?
        .ok_or_else(|| CmdError::user("No menu is open"))?;
    let changed = ask_variable(&core, &inv, &pressed, &var).await;
    // Refresh even if the user cancelled the prompt.
    core.update(|cx| menu::finish_read(cx, &reading))??;
    pressed.reread(&core).await?;
    pressed.reread_others(&core).await?;
    changed
}

pub(crate) fn from_menu(inv: &Invocation, name: &str) -> bool {
    menu::engine::invoked(inv).is_some_and(|call| &*call.name == name)
}

/// A personal launcher supplies no Git settings. Its commands use their own defaults.
pub(crate) fn git_call(inv: &Invocation) -> Option<Rc<menu::engine::MenuCall>> {
    menu::engine::invoked(inv).filter(|call| is_git_menu(&call.name))
}

/// File pickers return labels, which may quote commas or non-UTF-8 bytes.
pub(crate) fn file_operands(files: &[impl AsRef<str>]) -> impl Iterator<Item = std::ffi::OsString> {
    files
        .iter()
        .map(|name| RepoPath::from_label(name.as_ref()).to_os_string())
}

/// A shared action such as Squash takes the launching menu's selection, even when empty.
/// A later operation on behalf of that action must not inherit the selection.
pub(crate) fn args_of(core: &AsyncCx, inv: &Invocation, name: &str) -> Result<Vec<String>, CmdError> {
    if let Some(call) = git_call(inv) {
        if &*call.name != name {
            if !crate::arguments::declared(name, &call.command) {
                return Ok(Vec::new());
            }
            if !crate::arguments::declared(&call.name, &call.command) {
                return Ok(crate::arguments::shortcut_args(&call.name, &call.command).unwrap_or_default());
            }
        }
        return Ok(call.args.iter().map(ToString::to_string).collect());
    }
    let data = read_menu(core, name)?.ok_or_else(|| CmdError::user(format!("No menu named {name}")))?;
    let args = core.update(|cx| {
        let spec = make(cx.editor(), &data, &MenuContext::default(), |_| true).spec;
        saved_args(cx, inv, &spec)
    })??;
    Ok(args.iter().map(ToString::to_string).collect())
}

/// A direct refresh keeps the buffer's query unless the user set or saved a menu value.
pub(crate) fn refresh_value(
    core: &AsyncCx,
    inv: &Invocation,
    name: &str,
) -> Result<Option<Vec<Arc<str>>>, CmdError> {
    if git_call(inv).is_none() {
        if !core.read(|r| menu::engine::has_override(r, name))? {
            return Ok(None);
        }
        // The last generated menu may have belonged to a different kind of log.
        if name == crate::log::LOG_REFRESH_MENU
            && let Some(data) = read_menu(core, name)?
        {
            return core.update(|cx| {
                let ctx = place(cx, inv);
                let spec = generate(cx.editor(), &data, &ctx).spec;
                saved_args(cx, inv, &spec).map(Some)
            })?;
        }
    }
    crate::commit::menu_value(core, inv, name)
}

pub(crate) fn saved_args(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    spec: &MenuSpec,
) -> Result<Vec<Arc<str>>, CmdError> {
    let mut args = menu::engine::command_value_of(cx, spec);
    let ed = cx.editor();
    let command = ed.reg.commands.get(inv.command).ok_or(CmdError::Cancelled)?;
    crate::arguments::for_editor(ed, spec, &command.name, &mut args)?;
    Ok(args)
}

pub(crate) async fn run_git<S: AsRef<OsStr>>(
    core: &AsyncCx,
    repo: &RepoHandle,
    classes: Classes,
    args: &[S],
) -> Result<WriteOutcome, CmdError> {
    let argv = args.iter().map(AsRef::as_ref);
    let op = WriteOp::raw(GitInvocation::new(classes, argv));
    process_buffer::run(core, repo, GitRun::Write(op)).await
}

/// Runs a Git predicate such as `diff --quiet`. Exit 1 means false. Other failures are errors.
pub(crate) async fn git_test(
    repo: &RepoHandle,
    args: &[&str],
    cancel: &CancelToken,
) -> Result<bool, CmdError> {
    let out = repo
        .run(GitInvocation::read(args.iter().copied()), cancel.clone())
        .await
        .map_err(sections::git_error)?;
    if out.code() == Some(1) {
        return Ok(false);
    }
    out.checked(args.first().copied().unwrap_or("git"))
        .map_err(sections::git_error)?;
    Ok(true)
}

pub(crate) async fn read_git<S: AsRef<OsStr>>(repo: &RepoHandle, args: &[S]) -> Result<String, CmdError> {
    let out = read_git_bytes(repo, args).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Keep paths and data destined for Git or a file as bytes. They may contain invalid UTF-8.
pub(crate) async fn read_git_bytes<S: AsRef<OsStr>>(
    repo: &RepoHandle,
    args: &[S],
) -> Result<Bytes, CmdError> {
    read_git_bytes_with_cancel(repo, args, CancelToken::detached()).await
}

pub(crate) async fn read_git_bytes_with_cancel<S: AsRef<OsStr>>(
    repo: &RepoHandle,
    args: &[S],
    cancel: CancelToken,
) -> Result<Bytes, CmdError> {
    let argv = args.iter().map(AsRef::as_ref);
    let out = repo
        .run(GitInvocation::read(argv), cancel)
        .await
        .map_err(sections::git_error)?;
    let command = args
        .first()
        .and_then(|arg| arg.as_ref().to_str())
        .unwrap_or("git");
    out.complete_stdout(command).map_err(sections::git_error)
}

pub(crate) async fn confirm(core: &AsyncCx, inv: &Invocation, question: &str) -> Result<bool, CmdError> {
    confirm_as(core, Asker::of(inv), question).await
}

pub(crate) async fn confirm_as(core: &AsyncCx, asker: Asker, question: &str) -> Result<bool, CmdError> {
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(question),
    };
    Ok(matches!(
        ask(core, asker, &spec, None).await?,
        ArgValue::Bool(true)
    ))
}

pub(crate) async fn choose(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    candidates: &[String],
    default: Option<&str>,
    require_match: bool,
) -> Result<String, CmdError> {
    choose_with_history(
        core,
        Asker::of(inv),
        prompt,
        candidates,
        default,
        require_match,
        None,
    )
    .await
}

/// Callers using `AnyRevision` or `AnyLocalBranch` must prevent Git from parsing answers as options.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefInput {
    Revision,
    AnyRevision,
    LocalBranch,
    AnyLocalBranch,
    Branch { allow_new: bool },
    Tag { allow_new: bool },
}

/// Use full names for cloned refs starting with `-`. A lone `-` means the previous branch.
pub(crate) fn check_rev(rev: &str) -> CmdResult {
    if rev.starts_with('-') && rev != "-" {
        return Err(CmdError::user(format!("Invalid branch or revision: {rev}")));
    }
    Ok(())
}

pub(crate) async fn choose_ref(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    candidates: &[String],
    given: Option<&str>,
    input: RefInput,
) -> Result<String, CmdError> {
    choose_ref_as(core, inv, Asker::of(inv), prompt, candidates, given, input).await
}

pub(crate) async fn choose_ref_as(
    core: &AsyncCx,
    inv: &Invocation,
    asker: Asker,
    prompt: &str,
    candidates: &[String],
    given: Option<&str>,
    input: RefInput,
) -> Result<String, CmdError> {
    let point = crate::point::AtPoint::read(core, inv)?;
    use crate::status::RefKind;
    let full = point.full_ref().filter(|name| candidates.contains(name));
    let revision = point.revision_in(candidates.iter().map(String::as_str));
    let default = match input {
        RefInput::Revision | RefInput::AnyRevision => full.as_deref().or(revision.as_deref()),
        _ => point
            .reference
            .as_ref()
            .filter(|(kind, _)| match input {
                RefInput::LocalBranch | RefInput::AnyLocalBranch => {
                    matches!(kind, RefKind::Head | RefKind::Local)
                }
                RefInput::Branch { .. } => *kind != RefKind::Tag,
                RefInput::Tag { .. } => *kind == RefKind::Tag,
                RefInput::Revision | RefInput::AnyRevision => true,
            })
            .map(|(_, name)| full.as_deref().unwrap_or(name))
            .filter(|name| candidates.iter().any(|c| c == name)),
    };
    // A caller's default is a branch, named as `RefNames::all` offers it.
    let named = given.map(|name| {
        let full = format!("refs/heads/{name}");
        if matches!(input, RefInput::Revision | RefInput::AnyRevision) && candidates.contains(&full) {
            full.into()
        } else {
            crate::branch::branch_rev(name)
        }
    });
    let default = default.or(match input {
        RefInput::Revision | RefInput::AnyRevision => named.as_deref(),
        _ => given,
    });
    let answer = choose_with_history(
        core,
        asker,
        prompt,
        candidates,
        default,
        matches!(
            input,
            RefInput::LocalBranch
                | RefInput::AnyLocalBranch
                | RefInput::Branch { allow_new: false }
                | RefInput::Tag { allow_new: false }
        ),
        Some(REVISION_HISTORY),
    )
    .await?;
    if !matches!(
        input,
        RefInput::AnyRevision
            | RefInput::AnyLocalBranch
            | RefInput::Branch { allow_new: false }
            | RefInput::Tag { allow_new: false }
    ) {
        check_rev(&answer)?;
    }
    Ok(answer)
}

pub(crate) async fn choose_with_history(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    candidates: &[String],
    default: Option<&str>,
    require_match: bool,
    history: Option<&str>,
) -> Result<String, CmdError> {
    match pick_with_history(core, asker, prompt, candidates, default, require_match, history).await? {
        Choice::Candidate(c) => Ok(c.text.to_string()),
        Choice::Input(text) => Ok(text.trim().to_owned()),
    }
}

/// A literal submission can spell the same text as a row but name a different ref.
pub(crate) async fn pick_with_history(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    candidates: &[String],
    default: Option<&str>,
    require_match: bool,
    history: Option<&str>,
) -> Result<Choice, CmdError> {
    let mut rows = candidates.iter().map(|c| Candidate::new(c.as_str())).collect();
    offer_default(&mut rows, default, require_match);
    let source = StaticSource::choices(prompt, Category::Custom(Arc::from("git")), rows);
    let mut spec = SessionSpec {
        require_match,
        history: history.map(Arc::from),
        ..candidate_spec(source, default)
    };
    if !require_match && history == Some(REVISION_HISTORY) {
        spec.prefer_input = Some(crate::revision::expression);
    }
    match pick(core, asker, spec).await? {
        Choice::Input(text) if text.trim().is_empty() => default
            .map(|name| Choice::Candidate(Candidate::new(name)))
            .ok_or_else(|| CmdError::user(format!("{prompt}: nothing given"))),
        choice => Ok(choice),
    }
}

pub(crate) async fn pick_candidate(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    rows: Vec<Candidate>,
    default: Option<&str>,
) -> Result<Choice, CmdError> {
    // Worktrees and running commands are snapshots of repository state.
    let source = StaticSource::new(prompt, Category::Custom(Arc::from("git")), rows);
    pick(core, Asker::of(inv), candidate_spec(source, default)).await
}

fn candidate_spec(source: StaticSource, default: Option<&str>) -> SessionSpec {
    let prompt = source.name();
    let label = match default {
        Some(default) => format!("{prompt} (default {default}): "),
        None => format!("{prompt}: "),
    };
    SessionSpec {
        require_match: true,
        sort: SortOrder::Store,
        default: default.map(Arc::from),
        ..SessionSpec::new(label, Rc::new(source))
    }
}

/// A valid revision or historical path may be missing from the listing.
pub(crate) fn offer_default(candidates: &mut Vec<Candidate>, default: Option<&str>, require_match: bool) {
    if !require_match
        && let Some(value) = default
        && !candidates.iter().any(|c| &*c.text == value)
    {
        candidates.insert(0, Candidate::new(value));
    }
}

struct LiteralDefault(Option<Arc<str>>);

impl Source for LiteralDefault {
    fn name(&self) -> &str {
        "git-literal"
    }

    fn category(&self) -> Category {
        Category::Text
    }

    fn literal_query(&self) -> bool {
        true
    }

    fn debounce(&self) -> Duration {
        Duration::ZERO
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> CmdResult {
        let row = if req.input.is_empty() {
            self.0.clone().map(|s| Candidate::new(s).with_key("default"))
        } else {
            Some(Candidate::new(req.input))
        };
        deliver(cx, sink, CandidateBatch(row.into_iter().collect()));
        Ok(())
    }
}

pub(crate) async fn read_literal(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    default: Option<Arc<str>>,
    history: Option<&str>,
) -> Result<String, CmdError> {
    Ok(read_literal_choice(core, inv, prompt, default, history).await?.0)
}

/// An accepted default may name a ref even when the same text typed by hand is a glob.
pub(crate) async fn read_literal_choice(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    default: Option<Arc<str>>,
    history: Option<&str>,
) -> Result<(String, bool), CmdError> {
    let spec = SessionSpec {
        default: default.clone(),
        history: history.map(Arc::from),
        ..SessionSpec::new(prompt, Rc::new(LiteralDefault(default.clone())))
    };
    let (value, proposed) = match pick(core, Asker::of(inv), spec).await? {
        Choice::Candidate(row) => (row.text, row.key.as_deref() == Some("default")),
        Choice::Input(text) if text.is_empty() => (default.unwrap_or(text), true),
        Choice::Input(text) => (text, false),
    };
    if value.trim_ascii().is_empty() {
        return Err(CmdError::user("No value given"));
    }
    Ok((value.to_string(), proposed))
}

pub(crate) async fn read_text(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    initial: &str,
    history: Option<&str>,
) -> Result<String, CmdError> {
    read_text_as(core, Asker::of(inv), prompt, initial, history).await
}

pub(crate) async fn read_text_as(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    initial: &str,
    history: Option<&str>,
) -> Result<String, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(prompt),
        history: history.map(Arc::from),
        initial: if initial.is_empty() {
            Initial::Empty
        } else {
            Initial::Text(Arc::from(initial))
        },
    };
    match ask(core, asker, &spec, None).await? {
        ArgValue::Text(text) => Ok(text.to_string()),
        _ => Ok(String::new()),
    }
}

/// Reject shell operators and expansions. Preserve Git selectors like `HEAD@{1}`
/// while rejecting brace expansions like `{a,b}` and `{1..3}`.
pub(crate) fn shell_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    // The open unquoted braces of the word, and whether the innermost lists words.
    let mut braces = 0usize;
    let mut listing = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        q => word.push(q),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            e @ ('"' | '\\' | '$' | '`') => word.push(e),
                            '\n' => {}
                            other => {
                                word.push('\\');
                                word.push(other);
                            }
                        },
                        '$' | '`' => return None,
                        q => word.push(q),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some('\n') | None => {}
                    Some(e) => word.push(e),
                }
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '$' | '`' | '*' | '?' | '[' => return None,
            '~' | '#' if !in_word => return None,
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                braces = 0;
                listing = false;
            }
            c => {
                match c {
                    '{' => {
                        braces += 1;
                        listing = false;
                    }
                    '}' if braces > 0 && listing => return None,
                    '}' if braces > 0 => braces -= 1,
                    ',' if braces > 0 => listing = true,
                    '.' if braces > 0 && chars.peek() == Some(&'.') => listing = true,
                    _ => {}
                }
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Some(words)
}

async fn run_git_command(core: AsyncCx, inv: Invocation, here: bool) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let dir = if here {
        core.read(|r| sections::buffer_dir(r.editor(), &inv))?
    } else {
        None
    };
    let label = match &dir {
        Some(dir) => format!(
            "Git subcommand (in {}): git ",
            ned_core::files::visit::abbreviate_dir(dir)
        ),
        None => "Git subcommand (in top level): git ".to_owned(),
    };
    let line = read_text(&core, &inv, &label, "", Some(GIT_COMMAND_HISTORY)).await?;
    let words = shell_words(&line)
        .ok_or_else(|| CmdError::user("Only git's own arguments run here: the line uses the shell"))?;
    if words.is_empty() {
        return Err(CmdError::user("No git command given"));
    }
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    if let Some(dir) = dir {
        args.extend([
            "-C".into(),
            crate::suffixes::git_path(&repo.paths().worktree, &dir)?,
        ]);
    }
    args.extend(words.into_iter().map(Into::into));
    // Any command may write: it keeps the Write lane's order, and its token stops it.
    let classes = Classes::INDEX | Classes::WORKTREE | Classes::REFS | Classes::CONFIG | Classes::SEQUENCER;
    remote::network(&core, &inv, &repo, NetworkOp::user_command(classes, args)).await
}

async fn run_shell_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let repo = current_repository(&core, &inv).await?;
    let top = repo.paths().worktree.clone();
    let here = core
        .read(|r| inv.directory(r.editor()))?
        .unwrap_or_else(|| top.clone());
    // The root pivot moves to the project of the buffer's directory and back to the top level.
    let origin = Origin {
        dir: here,
        back: top.clone(),
    };
    let (line, dir) = ned_core::shell::read_async(&core, &inv, origin, top).await?;
    ned_core::shell::run_async(&core, &inv, &line, &dir).await
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let openers: [(&str, StaticPlace, &str, AsyncRun); 15] = [
        (
            "git.dispatch",
            StaticPlace::Anywhere,
            "Show the git dispatch menu: every git menu and command.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.dispatch").await }),
        ),
        (
            "git.branch",
            StaticPlace::Anywhere,
            "Show the branch menu: check out, create, rename, reset, delete, configure.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.branch").await }),
        ),
        (
            "git.branch_configure",
            StaticPlace::Anywhere,
            "Show the branch configuration menu: the current branch's variables, the repository's defaults \
             and how new branches track.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.branch_configure").await }),
        ),
        (
            "git.remote",
            StaticPlace::Anywhere,
            "Show the remote menu: add, rename, remove, configure and prune remotes.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.remote").await }),
        ),
        (
            "git.remote_configure",
            StaticPlace::Anywhere,
            "Show the menu of the current remote's configuration. With Git 2.48 or later, choose how fetch \
             follows the remote's default branch.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.remote_configure").await }),
        ),
        (
            "git.fetch",
            StaticPlace::Anywhere,
            "Show the fetch menu: from the push remote, the upstream, a remote or all.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.fetch").await }),
        ),
        (
            "git.pull",
            StaticPlace::Anywhere,
            "Show the pull menu: pull from the push remote, the upstream or elsewhere.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.pull").await }),
        ),
        (
            "git.push",
            StaticPlace::Anywhere,
            "Show the push menu: push to the push remote, the upstream or elsewhere.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.push").await }),
        ),
        (
            "git.stash",
            StaticPlace::Anywhere,
            "Show the stash menu: stash, snapshot, apply, pop, drop and show stashes.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.stash").await }),
        ),
        (
            "git.submodule",
            StaticPlace::Anywhere,
            "Show the submodule menu: add, populate, update, synchronize and remove modules.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.submodule").await }),
        ),
        (
            "git.log_refresh",
            StaticPlace::Modes(&["git-page"]),
            "In a Git buffer, open the menu for log arguments and the author and date margin.",
            |core, inv, _| Box::pin(crate::log::refresh_menu(core, inv)),
        ),
        (
            "git.run",
            StaticPlace::Anywhere,
            "Show the run menu: run a git or shell command in the repository.",
            |core, inv, _| Box::pin(async move { open(&core, &inv, "git.run").await }),
        ),
        (
            "git.run_git",
            StaticPlace::Anywhere,
            "Run a git command read after `git ` in the repository's top level.",
            |core, inv, _| Box::pin(run_git_command(core, inv, false)),
        ),
        (
            "git.run_git_here",
            StaticPlace::Anywhere,
            "Run a git command read after `git ` in the buffer's directory.",
            |core, inv, _| Box::pin(run_git_command(core, inv, true)),
        ),
        (
            "git.run_shell",
            StaticPlace::Anywhere,
            "Run a shell command in the repository's top level, its output in a terminal popup.",
            |core, inv, _| Box::pin(run_shell_command(core, inv)),
        ),
    ];
    for (name, place, doc, run) in openers {
        reg.command(CommandDef::at(place, name, doc, Handler::Async(run)))?;
    }
    menu::engine::define_argument_filter(reg, crate::arguments::for_editor);
    menu::where_is::define_lister(reg, list_menus);
    menu::edit::define_generator(
        reg,
        menu::edit::Generator {
            templates,
            open: open_submenu,
            changed: edits_changed,
            rebuild: |_, _| false,
        },
    );
    reg.command(CommandDef::at(
        StaticPlace::Internal,
        VARIABLE_COMMAND,
        "In an open menu (such as `git.dispatch`): change the git variable of the menu key that ran it, and \
         show the menu again.",
        Handler::Async(|core, inv, args| Box::pin(variable_command(core, inv, args))),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(entries: &[(&str, &str)]) -> RepoConfig {
        let raw: Vec<u8> = entries
            .iter()
            .flat_map(|(k, v)| format!("{k}\n{v}\0").into_bytes())
            .collect();
        RepoConfig::parse(&raw)
    }

    #[test]
    fn editing_multiple_urls_preserves_commas_and_backslashes() {
        let urls = [r"C:\east,west".to_owned(), "ssh://host/repo".to_owned()];
        let edited = variable_text(&urls).replace("host", "other");
        assert_eq!(
            variable_values(&edited, true, "remote.origin.url"),
            [r"C:\east,west", "ssh://other/repo"]
        );
        let value = variable_text(&["../east,west".to_owned()]);
        assert_eq!(
            variable_values(&value.replace(r"\054west", ""), true, "remote.origin.url"),
            ["../east"]
        );
        assert_eq!(
            variable_values("one , two ", true, "remote.origin.pushurl"),
            ["one ", " two "]
        );
    }

    #[test]
    fn choices_show_the_configured_value_even_when_it_is_outside_the_cycle() {
        assert_eq!(
            choice_list(&["true", "false"], Some("unset".into()), Some("yes")),
            "[true|false|*yes*|unset]"
        );
    }

    #[test]
    fn a_remote_with_a_fetch_mapping_survives_clearing_its_url() {
        let mut cfg = config(&[
            ("remote.pushDefault", "elsewhere"),
            ("remote.team.fork.url", "../peer"),
            ("remote.team.fork.fetch", "+refs/heads/*:refs/remotes/team.fork/*"),
        ]);
        cfg.set("remote.team.fork.url", &[]);
        assert_eq!(cfg.primary_remote(), Some("team.fork"));
        assert!(!cfg.usable("team.fork", Fetch));
        assert!(!cfg.usable("team.fork", Push));
        cfg.set("remote.team.fork.pushurl", &["../publish"]);
        assert!(cfg.usable("team.fork", Push));
        assert!(!cfg.usable("team.fork", Fetch));
        cfg.set("remote.team.fork.pushurl", &[]);
        cfg.set("remote.team.fork.fetch", &[]);
        assert!(cfg.remotes().is_empty());
    }

    #[test]
    fn an_upstream_can_be_local_or_an_explicit_path_but_not_a_stale_name() {
        let mut ctx = MenuContext {
            branch: Some("main".to_owned()),
            config: config(&[("branch.main.merge", "refs/heads/topic")]),
            ..Default::default()
        };
        for remote in [
            ".",
            "../peer",
            r"C:\peer",
            "ssh://host/repo",
            "user@host:repo",
            "gone",
            "gone@work",
        ] {
            ctx.config.set("branch.main.remote", &[remote]);
            let valid = !matches!(remote, "gone" | "gone@work");
            assert_eq!(ctx.valid_upstream(Push).is_some(), valid);
            assert_eq!(When::Upstream.holds(&ctx), valid);
        }
    }

    #[test]
    fn pull_names_its_configured_targets_before_the_first_fetch() {
        let ctx = MenuContext {
            branch: Some("main".to_owned()),
            config: config(&[
                ("branch.main.remote", "origin"),
                ("branch.main.merge", "refs/heads/topic"),
                ("branch.main.pushRemote", "origin"),
                ("remote.origin.url", "../peer"),
            ]),
            ..Default::default()
        };
        assert_eq!(ctx.pull_target(), "origin/main");
        assert_eq!(ctx.upstream_pull(), "refs/heads/topic of origin");
    }

    #[test]
    fn configuration_keys_fold_case_but_subsections() {
        let config = config(&[("branch.Main.pushRemote", "origin"), ("core.bare", "false")]);
        assert_eq!(config.get("branch.Main.PUSHREMOTE"), Some("origin"));
        assert_eq!(config.get("branch.main.pushremote"), None);
        assert_eq!(config.get("Core.Bare"), Some("false"));
        let mut multi = RepoConfig::parse(b"remote.o.url\na\0remote.o.url\nb\0flag\0");
        assert_eq!(multi.all("remote.o.url"), ["a", "b"]);
        assert_eq!(multi.get("remote.o.url"), Some("b"));
        assert_eq!(multi.get("flag"), Some("true"));
        assert_eq!(multi.remotes(), ["o"]);
        multi.set("remote.p.url", &["c"]);
        multi.set("remote.o.url", &[]);
        assert_eq!(
            multi.remotes(),
            ["p"],
            "setting a remote's URL adds or removes the remote"
        );
        multi.set("Branch.main.Rebase", &["true"]);
        assert_eq!(multi.get("branch.main.rebase"), Some("true"));
    }
}
