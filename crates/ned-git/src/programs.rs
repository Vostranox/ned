// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Even `git status` can start programs named in an unpacked repository's configuration.
//! Until trusted, replace repository-only programs with user settings or safe defaults.
//! Refuse commands whose results would change, such as staging without a clean filter.
//! Include checked-out submodules because Git reads their status too.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwapOption;
use futures_util::future::BoxFuture;
use gix::bstr::{BStr, BString, ByteSlice as _};
use ned_base::CancelToken;
use ned_platform::fs::Stat;
use ned_platform::fs::local::stat_of;
use tokio_util::bytes::Bytes;

use crate::cli::display::command_args;
use crate::cli::{Invocation, Runner};
use crate::error::GitError;
use crate::gix_reads;
use crate::repo::RepoPaths;
use crate::repo::class::Classes;

/// The hooks git runs for commands ned starts by itself: writing an index, moving a ref.
const OWN_HOOKS: [&str; 2] = ["post-index-change", "reference-transaction"];

const NAMED: usize = 3;

/// The service asks once per worktree and program list, then again after `trust_changed`.
pub trait ProgramTrust: Send + Sync {
    fn trusted(&self, worktree: PathBuf, programs: Arc<Programs>) -> BoxFuture<'static, bool>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoTrust;

impl ProgramTrust for NoTrust {
    fn trusted(&self, _: PathBuf, _: Arc<Programs>) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Monitor,
    Filter,
    Diff,
    Merge,
    MergeTool,
    Transfer,
    Signing,
    ModuleUpdate,
    Trailer,
    Prune,
    Alias,
    Hook,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Program {
    kind: Kind,
    /// The submodule whose configuration it is, empty for the worktree's own.
    module: BString,
    key: BString,
    value: BString,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Programs {
    list: Vec<Program>,
    /// The user's own values, in git's order.
    user: Vec<(BString, BString)>,
    names_hooks: bool,
}

impl Programs {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// A read may have this directory disabled even though a user commit will use it.
    pub fn repository_hooks_path(&self) -> bool {
        self.names_hooks
    }

    /// Escape controls and backslashes so different program lists cannot look identical.
    pub fn listing(&self) -> String {
        let mut text = String::new();
        let mut module = BStr::new("");
        for program in &self.list {
            if program.module != module {
                module = program.module.as_bstr();
                let _ = writeln!(text, "# {}", escaped(module));
            }
            let _ = writeln!(
                text,
                "{} = {}",
                escaped(program.key.as_bstr()),
                escaped(program.value.as_bstr())
            );
        }
        text
    }

    pub fn keys(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        self.list
            .iter()
            .filter(|p| seen.insert(&p.key))
            .map(|p| escaped(p.key.as_bstr()))
            .collect()
    }

    pub fn names(&self) -> Arc<str> {
        some_of(&self.keys())
    }

    pub(crate) fn names_filter(&self, filter: &BStr) -> bool {
        self.list
            .iter()
            .any(|p| p.kind == Kind::Filter && filter_name(&p.key) == filter)
    }

    pub(crate) fn filter_refused(&self, filter: &BStr) -> GitError {
        self.untrusted(|p| p.kind == Kind::Filter && filter_name(&p.key) == filter)
    }

    fn untrusted(&self, needed: impl Fn(&Program) -> bool) -> GitError {
        let needed = Programs {
            list: self.list.iter().filter(|p| needed(p)).cloned().collect(),
            ..Programs::default()
        };
        GitError::Untrusted {
            names: needed.names(),
        }
    }

    fn users(&self, key: &str) -> Option<&BStr> {
        self.user
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value.as_bstr())
    }

    fn without(&self, inv: &Invocation) -> Result<Invocation, GitError> {
        if self.list.iter().any(|p| needs(inv, p.kind)) {
            return Err(self.untrusted(|p| needs(inv, p.kind)));
        }
        let own = is_own(inv);
        let mut settings = Settings::default();
        for program in &self.list {
            self.replace(program, own, &mut settings);
        }
        if own && self.names_hooks {
            settings.no_hooks();
        }
        let mut inv = inv.clone();
        if self.list.iter().any(|p| p.kind == Kind::Diff) {
            inv.plain_diffs();
        }
        if self.list.iter().any(|p| p.key == "core.gitproxy") {
            // An empty variable counts as set, and git then reads no proxy from its configuration.
            inv = inv.env("GIT_PROXY_COMMAND", Some(OsString::new()));
        }
        settings.apply(inv)
    }

    /// A hook can appear after inspection. Skip the repository's hooks directory for ned's
    /// own commands unless a hook was found and trusted.
    fn unasked<'a>(&self, inv: &'a Invocation) -> Result<Cow<'a, Invocation>, GitError> {
        let found = self.list.iter().any(|p| p.key.starts_with(b"hooks/"));
        if !self.names_hooks || found || !is_own(inv) {
            return Ok(Cow::Borrowed(inv));
        }
        let mut settings = Settings::default();
        settings.no_hooks();
        settings.apply(inv.clone()).map(Cow::Owned)
    }

    fn replace(&self, program: &Program, own: bool, settings: &mut Settings) {
        let key = program.key.to_str_lossy();
        let mut user_or = |key: &str, default: &str| {
            let value = self.users(key).unwrap_or(BStr::new(default));
            settings.set(key.into(), value.to_owned());
        };
        match program.kind {
            Kind::Monitor => user_or("core.fsmonitor", "false"),
            Kind::Filter => {
                let name = filter_name(&program.key);
                let extension = program.key.starts_with(b"lfs.");
                for (part, off) in [
                    ("clean", ""),
                    ("smudge", ""),
                    ("process", ""),
                    ("required", "false"),
                ] {
                    let mut key = BString::from("filter.");
                    key.extend_from_slice(name);
                    key.extend_from_slice(format!(".{part}").as_bytes());
                    // The user's own LFS filter would run the repository's extension.
                    let users = self
                        .user
                        .iter()
                        .rev()
                        .find(|(k, _)| *k == key && !extension)
                        .map(|(_, value)| value.clone());
                    settings.set(key, users.unwrap_or_else(|| off.into()));
                }
            }
            // `cat` shows a file as it is, where no option turns the conversion off (a commit's own diff).
            Kind::Diff if key.ends_with(".textconv") => settings.set_from(self, &program.key, "cat"),
            // `--no-ext-diff` does not reach the diff git starts in a submodule for this format.
            Kind::Diff => {
                settings.set("diff.submodule".into(), "short".into());
                settings.set_from(self, &program.key, "");
            }
            // A driver that fails leaves a conflict.
            Kind::Merge | Kind::MergeTool => settings.set_from(self, &program.key, "false"),
            Kind::Transfer => match key.as_ref() {
                "core.sshcommand" => user_or(&key, "ssh"),
                "core.gitproxy" => {}
                "core.askpass" => user_or(&key, ""),
                "core.alternaterefscommand" => user_or(&key, "true"),
                _ if key.starts_with("protocol.") => user_or("protocol.ext.allow", "never"),
                _ if key.starts_with("credential.") => self.users_helpers(settings),
                _ if key.ends_with(".uploadpack") => {
                    settings.set_from(self, &program.key, "git-upload-pack");
                }
                _ if key.ends_with(".receivepack") => {
                    settings.set_from(self, &program.key, "git-receive-pack");
                }
                _ if key.ends_with(".vcs") => settings.set_from(self, &program.key, ""),
                _ => settings.set_from(self, &program.key, "false"),
            },
            Kind::Signing => match key.as_ref() {
                "gpg.x509.program" => user_or(&key, "gpgsm"),
                "gpg.ssh.program" => user_or(&key, "ssh-keygen"),
                "gpg.ssh.defaultkeycommand" => user_or(&key, ""),
                _ => user_or(&key, "gpg"),
            },
            Kind::ModuleUpdate => settings.set_from(self, &program.key, "none"),
            Kind::Trailer => settings.set_from(self, &program.key, "true"),
            Kind::Prune => {
                settings.set("gc.auto".into(), "0".into());
                settings.set("maintenance.auto".into(), "false".into());
            }
            Kind::Hook if own => match program.key.strip_suffix(b".command") {
                Some(hook) => {
                    let mut key = BString::from(hook);
                    key.extend_from_slice(b".enabled");
                    settings.set(key, "false".into());
                }
                None => settings.no_hooks(),
            },
            Kind::Hook | Kind::Alias => {}
        }
    }

    /// The user's credential helpers alone: an empty value drops the ones named before it.
    fn users_helpers(&self, settings: &mut Settings) {
        if settings.0.iter().any(|(key, _)| key == "credential.helper") {
            return;
        }
        settings.0.push(("credential.helper".into(), BString::default()));
        settings.0.extend(
            self.user
                .iter()
                .filter(|(key, _)| matches!(split(key.as_bstr()), ("credential", _, "helper")))
                .cloned(),
        );
    }
}

#[derive(Default)]
struct Settings(Vec<(BString, BString)>);

impl Settings {
    fn set(&mut self, key: BString, value: BString) {
        if self.0.iter().all(|(k, _)| *k != key) {
            self.0.push((key, value));
        }
    }

    fn no_hooks(&mut self) {
        self.set("core.hookspath".into(), "/dev/null".into());
    }

    fn apply(self, mut inv: Invocation) -> Result<Invocation, GitError> {
        for (n, (key, value)) in self.0.into_iter().enumerate() {
            // `--config-env` splits at the last `=`: a driver's name may hold one.
            let variable = format!("NED_GIT_CONFIG_{n}");
            let mut option = OsString::from("--config-env=");
            option.push(os(&key)?);
            option.push("=");
            option.push(&variable);
            inv = inv.global(option).env(variable, Some(os(&value)?));
        }
        Ok(inv)
    }

    fn set_from(&mut self, programs: &Programs, key: &BString, default: &str) {
        let users = programs.user.iter().rev().find(|(k, _)| k == key);
        self.set(
            key.clone(),
            users.map_or_else(|| default.into(), |(_, value)| value.clone()),
        );
    }
}

fn filter_name(key: &BString) -> &BStr {
    let (section, name, _) = split(key.as_bstr());
    if section == "lfs" {
        BStr::new("lfs")
    } else {
        name.unwrap_or_default()
    }
}

fn escaped(text: &BStr) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.to_str_lossy().chars() {
        if c.is_control() || c == '\\' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn some_of(keys: &[String]) -> Arc<str> {
    let shown = keys[..keys.len().min(NAMED)].join(", ");
    match keys.len().saturating_sub(NAMED) {
        0 => shown.into(),
        more => format!("{shown} and {more} more").into(),
    }
}

fn os(text: &BString) -> Result<OsString, GitError> {
    gix::path::from_byte_slice(text)
        .map(|path| path.as_os_str().to_owned())
        .map_err(GitError::repository)
}

/// Git lowercases the section and key, preserving the subsection.
fn split(key: &BStr) -> (&str, Option<&BStr>, &str) {
    let Some((section, rest)) = key.split_once_str(".") else {
        return ("", None, "");
    };
    let (subsection, name) = match rest.rsplit_once_str(".") {
        Some((subsection, name)) => (Some(subsection.as_bstr()), name),
        None => (None, rest),
    };
    (
        section.to_str().unwrap_or_default(),
        subsection,
        name.to_str().unwrap_or_default(),
    )
}

fn kind_of(key: &BStr) -> Option<Kind> {
    let (section, subsection, name) = split(key);
    let under = |prefix: &str| subsection.is_some_and(|s| s.starts_with(prefix.as_bytes()));
    Some(match (section, subsection.is_some(), name) {
        ("core", false, "fsmonitor") => Kind::Monitor,
        ("core", false, "sshcommand" | "gitproxy" | "askpass" | "alternaterefscommand")
        | ("credential", _, "helper")
        | ("remote", true, "uploadpack" | "receivepack" | "vcs") => Kind::Transfer,
        // `ext` is the transport whose address is a command. Git allows it only when told to.
        ("protocol", false, "allow") => Kind::Transfer,
        ("protocol", true, "allow") if subsection == Some(BStr::new("ext")) => Kind::Transfer,
        ("lfs", true, "path") if under("customtransfer.") => Kind::Transfer,
        ("filter", true, "clean" | "smudge" | "process") => Kind::Filter,
        ("lfs", true, "clean" | "smudge") if under("extension.") => Kind::Filter,
        ("diff", false, "external") | ("diff", true, "command" | "textconv") => Kind::Diff,
        ("merge", true, "driver") => Kind::Merge,
        ("mergetool", true, "cmd" | "path") => Kind::MergeTool,
        ("gpg", _, "program") | ("gpg", true, "defaultkeycommand") => Kind::Signing,
        ("submodule", true, "update") => Kind::ModuleUpdate,
        ("trailer", true, "command" | "cmd") => Kind::Trailer,
        ("gc", false, "recentobjectshook") => Kind::Prune,
        // Git can resolve `subtree` as an alias when the command is missing.
        ("alias", false, "subtree") => Kind::Alias,
        ("alias", true, "command") if subsection == Some(BStr::new("subtree")) => Kind::Alias,
        ("core", false, "hookspath") | ("hook", true, "command") => Kind::Hook,
        _ => return None,
    })
}

fn names_none(kind: Kind, key: &BStr, value: &BStr) -> bool {
    match kind {
        // Git's built-in monitor, on or off.
        Kind::Monitor => gix::config::Boolean::try_from(value).is_ok(),
        Kind::ModuleUpdate => !value.starts_with(b"!"),
        Kind::Transfer if key.starts_with(b"protocol.") => value == "never",
        _ => value.is_empty(),
    }
}

/// Whether the result of `inv` would be wrong without the programs of `kind`.
fn needs(inv: &Invocation, kind: Kind) -> bool {
    let args = command_args(inv.args());
    let word = |n: usize| args.get(n).and_then(|arg| arg.to_str()).unwrap_or_default();
    let has = |option: &str| {
        args.iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == option)
    };
    let classes = inv.classes();
    // Foreach runs in the modules. Run Git also takes the superproject's worktree.
    let foreach = !classes.contains(Classes::WORKTREE) && word(0) == "submodule" && word(1) == "foreach";
    match kind {
        Kind::Filter => {
            // Staging without the clean filter would store the wrong bytes.
            classes.intersects(Classes::INDEX | Classes::WORKTREE)
                || matches!(word(0), "add" | "update-index")
                || word(0) == "hash-object" && !has("--no-filters")
        }
        Kind::Merge => match word(0) {
            "merge" | "rebase" | "cherry-pick" | "revert" | "am" | "pull" | "subtree" => !classes.is_read(),
            "stash" => matches!(word(1), "apply" | "pop" | "branch"),
            "apply" => has("--3way"),
            _ => false,
        },
        Kind::MergeTool => word(0) == "mergetool" && !classes.is_read(),
        Kind::Transfer => {
            // Falling back to another helper can change the identity used for the transfer.
            word(0) == "ls-remote"
                || classes.contains(Classes::NETWORK)
                    && !foreach
                    && !matches!(word(0), "mergetool" | "bisect")
        }
        Kind::ModuleUpdate => word(0) == "submodule" && !classes.is_read() && !foreach,
        Kind::Prune => matches!(word(0), "gc" | "maintenance" | "prune" | "repack"),
        Kind::Alias => word(0) == "subtree",
        Kind::Monitor | Kind::Diff | Kind::Signing | Kind::Trailer | Kind::Hook => false,
    }
}

/// Only commands ned starts on its own should skip repository hooks.
fn is_own(inv: &Invocation) -> bool {
    inv.classes().is_read()
        || match command_args(inv.args()).first().and_then(|arg| arg.to_str()) {
            Some("update-index") => true,
            Some("update-ref") => !inv.is_user_command(),
            // A path-limited user commit may need a private index too.
            Some("commit") => false,
            _ => inv.sets("GIT_INDEX_FILE"),
        }
}

/// Match the NUL-delimited records read by [`parse`]. Git enters submodules via `.git`
/// and looks below the configured worktree. Visit each Git directory and worktree pair
/// once to break cycles.
pub(crate) const HOST: &str = concat!(
    r#"programs() {
        n='
'
        seen=$n
        todo=$n.$n
        while [ "$todo" ]; do
            module=${todo%%"$n"*}; todo=${todo#*"$n"}
            dir=${todo%%"$n"*}; todo=${todo#*"$n"}
            if [ "$module" ]; then set -- --git-dir=.git; else set --; fi
            at=$(git -C "$dir" "$@" rev-parse --absolute-git-dir --show-toplevel 2>/dev/null)
            code=$?
            if [ -z "$at" ]; then
                if [ $code = 128 ] && [ "$module" ]; then continue; fi
                printf 'failed\000'; return
            fi
            case $seen in *"$n=$at$n"*) continue;; esac
            seen=$seen=$at$n
            printf 'module\000%s\000' "$module"
            git -C "$dir" "$@" config --show-scope --show-origin -z --get-regexp '^(core|credential|remote|protocol|lfs|filter|diff|merge|mergetool|gpg|submodule|trailer|gc|hook|alias)\.(.*\.)?(fsmonitor|sshcommand|gitproxy|askpass|alternaterefscommand|helper|uploadpack|receivepack|vcs|allow|path|clean|smudge|process|required|external|command|textconv|driver|cmd|program|defaultkeycommand|update|recentobjectshook|hookspath|event|subtree)$'
            [ $? -le 1 ] || printf 'failed\000'
            if [ -z "$module" ]; then
                hooks=$(git -C "$dir" rev-parse --git-path hooks)
                case $hooks in /*) ;; *) hooks=$dir/$hooks;; esac
                for hook in post-index-change reference-transaction; do
                    if [ -x "$hooks/$hook" ]; then printf 'hook\000%s\000' "$hook"; fi
                done
            fi
            # Without a worktree there is one line.
            case $at in *"$n"*) ;; *) continue;; esac
            top=${at#*"$n"}
            case $top in *"$n"*) printf 'failed\000'; return;; esac
            links=$({
                git -C "$top" --git-dir="${at%%"$n"*}" -c core.fsmonitor=false -c core.quotePath=false ls-files -s ||
                    printf '160000 0 0\t"\n'
            } | sed -n 's/^160000 [0-9a-f]* [0-3]"#,
    "\t",
    r#"//p')
            while [ "$links" ]; do
                link=${links%%"$n"*}
                case $links in *"$n"*) links=${links#*"$n"};; *) links=;; esac
                # Git quotes a path that holds a newline.
                case $link in '"'*) printf 'failed\000'; return;; esac
                if [ ! -h "$top/$link" ] && [ -e "$top/$link/.git" ]; then
                    todo=$todo$module$link/$n$top/$link$n
                fi
            done
        done
    }; "#
);

/// [`HOST`]'s output on one line of hexadecimal digits: a shell keeps no NUL in a variable.
pub(crate) const HOST_LINE: &str = "$(programs | od -An -v -tx1 | tr -d ' \\n')";

pub(crate) fn from_host(line: &str) -> Result<(Programs, BTreeSet<String>), GitError> {
    let digits = line.trim();
    let bytes: Option<Vec<u8>> = (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(digits.get(at..at + 2)?, 16).ok())
        .collect();
    let bytes = bytes.ok_or_else(|| GitError::parse("config --list", "no hexadecimal digits"))?;
    if bytes.is_empty() {
        return Err(GitError::parse("config --list", "no listing"));
    }
    let listings = parse(&bytes)?;
    // The host has already walked populated gitlinks, including checkouts with no settings.
    let populated = listings
        .iter()
        .filter_map(|l| l.module.strip_suffix(b"/"))
        .map(|path| path.to_str_lossy().into_owned())
        .collect();
    Ok((found(&listings), populated))
}

#[derive(Debug, Default)]
struct Listing {
    module: BString,
    settings: Vec<Setting>,
    hooks: Vec<String>,
}

#[derive(Debug)]
struct Setting {
    /// It comes from the system's, the user's or the command's configuration.
    user: bool,
    origin: BString,
    key: BString,
    value: BString,
}

/// `module` and its path start a listing. Each setting has three NUL-terminated fields
/// (scope, origin and `key\nvalue`), with the value optional.
fn parse(bytes: &[u8]) -> Result<Vec<Listing>, GitError> {
    let cut = || GitError::parse("config --list", "a cut listing");
    let mut listings: Vec<Listing> = Vec::new();
    let mut fields = bytes.strip_suffix(b"\0").ok_or_else(cut)?.split(|&b| b == 0);
    while let Some(field) = fields.next() {
        if field == b"module" {
            listings.push(Listing {
                module: fields.next().ok_or_else(cut)?.into(),
                ..Listing::default()
            });
            continue;
        }
        let listing = listings.last_mut().ok_or_else(cut)?;
        match field {
            b"failed" => return Err(GitError::parse("config --list", "git could not read it")),
            b"hook" => {
                let name = fields.next().ok_or_else(cut)?;
                listing.hooks.push(String::from_utf8_lossy(name).into_owned());
            }
            scope => {
                let origin = fields.next().ok_or_else(cut)?;
                let setting = fields.next().ok_or_else(cut)?;
                // A name without a value reads as true.
                let (key, value) = setting.split_once_str("\n").unwrap_or((setting, b"true"));
                listing.settings.push(Setting {
                    // Any scope git may add later counts as the repository's.
                    user: matches!(scope, b"system" | b"global" | b"command"),
                    origin: origin.into(),
                    key: key.into(),
                    value: value.into(),
                });
            }
        }
    }
    Ok(listings)
}

fn found(listings: &[Listing]) -> Programs {
    let mut programs = Programs::default();
    for listing in listings {
        let settings = &listing.settings;
        let users = || settings.iter().filter(|s| s.user);
        for setting in settings.iter().filter(|s| !s.user) {
            let Some(kind) = kind_of(setting.key.as_bstr()) else {
                continue;
            };
            let alike = users().any(|u| u.key == setting.key && u.value == setting.value);
            let idle = kind == Kind::Hook && !own_hook(&setting.key, settings);
            if alike || idle || names_none(kind, setting.key.as_bstr(), setting.value.as_bstr()) {
                continue;
            }
            programs.list.push(Program {
                kind,
                module: listing.module.clone(),
                key: setting.key.clone(),
                value: setting.value.clone(),
            });
        }
        if programs.user.is_empty() {
            programs.user = users().map(|s| (s.key.clone(), s.value.clone())).collect();
        }
        if listing.module.is_empty() {
            // The default .git/hooks belongs to the repository too.
            let named = settings.iter().rfind(|s| s.key == "core.hookspath");
            programs.names_hooks = named.is_some_and(|s| !s.user);
            if named.is_none_or(|s| !s.user) {
                let dir = named.map_or(".git/hooks".into(), |s| s.value.clone());
                programs.list.extend(listing.hooks.iter().map(|hook| Program {
                    kind: Kind::Hook,
                    module: BString::default(),
                    key: format!("hooks/{hook}").into(),
                    value: dir.clone(),
                }));
            }
        }
    }
    programs
}

fn own_hook(key: &BString, settings: &[Setting]) -> bool {
    let Some(name) = key.strip_suffix(b".command") else {
        return false;
    };
    settings
        .iter()
        .any(|s| s.key.strip_suffix(b".event") == Some(name) && OWN_HOOKS.iter().any(|hook| s.value == *hook))
}

struct Place {
    module: BString,
    paths: RepoPaths,
}

struct Candidate {
    module: BString,
    dir: PathBuf,
    names: bool,
}

#[derive(Default)]
struct Look {
    candidates: Vec<Candidate>,
    /// The metadata of every file read, from before it was read.
    stamps: Vec<(PathBuf, Option<Stat>)>,
}

impl Look {
    fn stamp(&mut self, path: PathBuf) -> PathBuf {
        let now = stamp(&path);
        self.stamps.push((path.clone(), now));
        path
    }
}

fn look(paths: &RepoPaths) -> Result<Look, GitError> {
    let mut look = Look::default();
    let mut places = vec![Place {
        module: BString::default(),
        paths: paths.clone(),
    }];
    let mut seen = BTreeSet::new();
    while let Some(Place { module, paths }) = places.pop() {
        // Canonicalize to break submodule cycles. Two checkouts of one Git directory
        // can contain different submodules.
        let real = |dir: &Path| ned_platform::path::canonical(dir).unwrap_or_else(|_| dir.to_owned());
        if !seen.insert((real(&paths.git_dir), real(&paths.worktree))) {
            continue;
        }
        let configs = [
            look.stamp(paths.common_dir.join("config")),
            look.stamp(paths.git_dir.join("config.worktree")),
        ];
        let names = configs.iter().any(|file| may_name(file));
        let mut candidate = names;
        if module.is_empty() {
            for (_, hook) in own_hooks(&paths.common_dir.join("hooks")) {
                candidate |= look.stamp(hook).is_file();
            }
        } else {
            // Let Git resolve unusual submodules with a `commondir`.
            candidate |= look.stamp(paths.git_dir.join("commondir")).exists();
        }
        let index = look.stamp(paths.git_dir.join("index"));
        let links = gix_reads::submodule_paths(&index)?;
        let mut worktrees = vec![paths.worktree.clone()];
        if !links.is_empty() && !module.is_empty() {
            for file in &configs {
                if let Ok(text) = std::fs::read(file) {
                    worktrees.extend(gix_reads::named_worktree(&text, &paths.git_dir)?);
                }
            }
        }
        for (worktree, path) in worktrees
            .iter()
            .flat_map(|dir| links.iter().map(move |link| (dir, link)))
        {
            let worktree = path.under(worktree);
            look.stamp(worktree.join(".git"));
            if let Some(paths) = gix_reads::git_dirs(&worktree) {
                let mut module = module.clone();
                module.extend_from_slice(path.as_bytes());
                module.push(b'/');
                places.push(Place { module, paths });
            }
        }
        if candidate {
            look.candidates.push(Candidate {
                module,
                dir: paths.worktree,
                names,
            });
        }
    }
    look.candidates.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(look)
}

fn own_hooks(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    // Git for Windows also runs `NAME.exe`.
    let endings: &[&str] = if ned_platform::RUNNING_ON_WINDOWS {
        &["", ".exe"]
    } else {
        &[""]
    };
    OWN_HOOKS
        .iter()
        .flat_map(|hook| {
            endings
                .iter()
                .map(move |ending| (*hook, dir.join(format!("{hook}{ending}"))))
        })
        .collect()
}

fn may_name(file: &Path) -> bool {
    match std::fs::read(file) {
        Ok(text) => text_may_name(&text),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

fn text_may_name(text: &[u8]) -> bool {
    // Defer parse failures to Git.
    let Ok(config) = gix::config::File::try_from(text.as_bstr()) else {
        return true;
    };
    config.sections().any(|section| {
        let header = section.header();
        let name = header.name().to_ascii_lowercase();
        if matches!(name.as_slice(), b"include" | b"includeif") {
            return true;
        }
        let subsection = header.subsection_name();
        section.value_names().any(|value| {
            let mut key = BString::from(name.clone());
            key.push(b'.');
            if let Some(subsection) = subsection {
                key.extend_from_slice(subsection);
                key.push(b'.');
            }
            key.extend_from_slice(value.to_ascii_lowercase().as_bytes());
            match kind_of(key.as_bstr()) {
                Some(Kind::Monitor) => section
                    .values(&value)
                    .iter()
                    .any(|v| !names_none(Kind::Monitor, key.as_bstr(), v.as_bstr())),
                kind => kind.is_some(),
            }
        })
    })
}

/// Track missing includes too, since they can appear later. `None` leaves resolution to Git.
fn includes(listing: &Listing, dir: &Path) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for setting in listing.settings.iter().filter(|s| !s.user) {
        if !matches!(
            split(setting.key.as_bstr()),
            ("include", None, "path") | ("includeif", Some(_), "path")
        ) {
            continue;
        }
        if setting.value.starts_with(b"~") || setting.value.starts_with(b"%") {
            return None;
        }
        let origin = setting.origin.strip_prefix(b"file:")?;
        let origin = gix::path::from_byte_slice(origin).ok()?;
        let named = gix::path::from_byte_slice(&setting.value).ok()?;
        files.push(dir.join(origin).parent()?.join(named));
    }
    Some(files)
}

fn files_shown(listing: &Listing, dir: &Path) -> BTreeSet<PathBuf> {
    listing
        .settings
        .iter()
        .filter_map(|s| gix::path::from_byte_slice(s.origin.strip_prefix(b"file:")?).ok())
        .map(|file| dir.join(file))
        .collect()
}

fn stamp(path: &Path) -> Option<Stat> {
    std::fs::metadata(path).ok().map(|meta| stat_of(&meta))
}

struct Seen {
    programs: Arc<Programs>,
    stamps: Vec<(PathBuf, Option<Stat>)>,
    /// Reuse the listing only when file stamps cover every input to it.
    complete: bool,
}

pub(crate) struct Guard {
    paths: RepoPaths,
    trust: Arc<dyn ProgramTrust>,
    seen: tokio::sync::Mutex<Option<Seen>>,
    host: ArcSwapOption<Programs>,
    decided: tokio::sync::Mutex<Option<(Arc<Programs>, bool)>>,
    left_out: ArcSwapOption<Programs>,
}

impl std::fmt::Debug for Guard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Guard")
            .field("worktree", &self.paths.worktree)
            .field("left_out", &self.left_out.load())
            .finish_non_exhaustive()
    }
}

impl Guard {
    pub fn new(paths: RepoPaths, trust: Arc<dyn ProgramTrust>, host: Option<Programs>) -> Self {
        Self {
            paths,
            trust,
            seen: tokio::sync::Mutex::default(),
            host: ArcSwapOption::from(host.map(Arc::new)),
            decided: tokio::sync::Mutex::default(),
            left_out: ArcSwapOption::empty(),
        }
    }

    pub fn found_on_host(&self, programs: Programs) {
        if self.host.load().as_deref() != Some(&programs) {
            self.host.store(Some(Arc::new(programs)));
        }
    }

    pub async fn forget_decision(&self) -> bool {
        self.decided.lock().await.take().is_some()
    }

    pub fn left_out(&self) -> Option<Arc<Programs>> {
        self.left_out.load_full()
    }

    pub async fn programs(&self, runner: &Runner, cancel: &CancelToken) -> Result<Arc<Programs>, GitError> {
        if crate::remote::is_remote(&self.paths.worktree) {
            return Ok(self.host.load_full().unwrap_or_default());
        }
        // Commands that start together wait for one look at the files.
        let mut seen = tokio::select! {
            seen = self.seen.lock() => seen,
            () = cancel.cancelled() => return Err(GitError::Cancelled),
        };
        let known = seen.take();
        let paths = self.paths.clone();
        // Keep commands from queuing behind directory walks on the CPU pool.
        let looked = tokio::task::spawn_blocking(move || match known {
            Some(known) if known.complete && known.stamps.iter().all(|(path, was)| stamp(path) == *was) => {
                Ok(known)
            }
            _ => Err(look(&paths)),
        })
        .await
        .map_err(|_| GitError::Closed)?;
        let now = match looked {
            Ok(known) => known,
            Err(look) => self.list(look?, runner, cancel).await?,
        };
        let programs = Arc::clone(&now.programs);
        *seen = Some(now);
        Ok(programs)
    }

    async fn list(&self, look: Look, runner: &Runner, cancel: &CancelToken) -> Result<Seen, GitError> {
        let mut listings = Vec::new();
        let mut stamps = look.stamps;
        let mut complete = true;
        for candidate in look.candidates {
            let submodule = !candidate.module.is_empty();
            // Let Git evaluate conditional includes and report where each setting came from.
            let listed = runner.list_config(&candidate.dir, submodule, cancel).await?;
            let mut listing = Listing {
                module: candidate.module,
                settings: settings(&listed)?,
                hooks: Vec::new(),
            };
            if submodule && candidate.names && listing.settings.iter().all(|s| s.user) {
                let dir = candidate.dir.display();
                return Err(GitError::parse("config --list", format!("nothing of {dir}")));
            }
            let files = includes(&listing, &candidate.dir).unwrap_or_else(|| {
                complete = false;
                Vec::new()
            });
            // Switching branches can change the active includes without changing any files.
            complete &= !listing
                .settings
                .iter()
                .any(|s| s.key.starts_with(b"includeif.onbranch:"));
            let shown = files_shown(&listing, &candidate.dir);
            let hooks = if submodule {
                None
            } else {
                match listing.settings.iter().rfind(|s| s.key == "core.hookspath") {
                    None => Some(self.paths.common_dir.join("hooks")),
                    Some(named) if named.user => None,
                    // Let Git expand the configured path.
                    Some(_) => Some(runner.hooks_dir(&candidate.dir, cancel).await?),
                }
            };
            let (found, more) = tokio::task::spawn_blocking(move || {
                let more: Vec<_> = files
                    .into_iter()
                    .chain(shown)
                    .map(|file| {
                        let now = stamp(&file);
                        (file, now)
                    })
                    .collect();
                let hooks: Vec<_> = hooks
                    .into_iter()
                    .flat_map(|dir| own_hooks(&dir))
                    .map(|(hook, file)| (hook, stamp(&file), file))
                    .collect();
                (hooks, more)
            })
            .await
            .map_err(|_| GitError::Closed)?;
            stamps.extend(more);
            for (hook, now, file) in found {
                if now.is_some() && listing.hooks.iter().all(|h| h != hook) {
                    listing.hooks.push(hook.to_owned());
                }
                stamps.push((file, now));
            }
            listings.push(listing);
        }
        Ok(Seen {
            programs: Arc::new(found(&listings)),
            stamps,
            complete,
        })
    }

    pub async fn untrusted(
        &self,
        runner: &Runner,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<Programs>>, GitError> {
        let programs = self.programs(runner, cancel).await?;
        self.without_trust(programs, cancel).await
    }

    async fn without_trust(
        &self,
        programs: Arc<Programs>,
        cancel: &CancelToken,
    ) -> Result<Option<Arc<Programs>>, GitError> {
        let run = programs.is_empty() || self.trusts(&programs, cancel).await?;
        let left_out = (!run).then_some(programs);
        self.left_out.store(left_out.clone());
        Ok(left_out)
    }

    async fn trusts(&self, programs: &Arc<Programs>, cancel: &CancelToken) -> Result<bool, GitError> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(GitError::Cancelled),
            trusted = async {
                let mut decided = self.decided.lock().await;
                if let Some((about, trusted)) = &*decided
                    && about == programs
                {
                    return *trusted;
                }
                let trusted = self
                    .trust
                    .trusted(self.paths.worktree.clone(), Arc::clone(programs))
                    .await;
                *decided = Some((Arc::clone(programs), trusted));
                trusted
            } => Ok(trusted),
        }
    }

    pub async fn prepare<'a>(
        &self,
        inv: &'a Invocation,
        runner: &Runner,
        cancel: &CancelToken,
    ) -> Result<Cow<'a, Invocation>, GitError> {
        let programs = self.programs(runner, cancel).await?;
        match self.without_trust(Arc::clone(&programs), cancel).await? {
            Some(left_out) => left_out.without(inv).map(Cow::Owned),
            None => programs.unasked(inv),
        }
    }
}

fn settings(listed: &Bytes) -> Result<Vec<Setting>, GitError> {
    let mut bytes = b"module\0\0".to_vec();
    bytes.extend_from_slice(listed);
    Ok(parse(&bytes)?
        .into_iter()
        .flat_map(|listing| listing.settings)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(settings: &[(&str, &str, &str)]) -> Vec<Listing> {
        let mut bytes = b"module\0\0".to_vec();
        for (scope, key, value) in settings {
            bytes.extend_from_slice(format!("{scope}\0file:.git/config\0{key}\n{value}\0").as_bytes());
        }
        parse(&bytes).expect("a whole listing")
    }

    fn programs(settings: &[(&str, &str, &str)]) -> Programs {
        found(&listing(settings))
    }

    fn argv(inv: &Invocation) -> Vec<String> {
        inv.argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn ordinary_configurations_need_no_listing() {
        for plain in [
            "",
            "[core]\n\tbare = false\n\tfsmonitor = true\n[remote \"origin\"]\n\turl = host:x\n",
            "[diff]\n\talgorithm = histogram\n[branch \"filter.x\"]\n\tclean = x\n",
            "# [core] fsmonitor = x\n",
        ] {
            assert!(!text_may_name(plain.as_bytes()), "{plain}");
        }
        for naming in [
            "[core] fsmonitor = ./run",
            "[CORE]\r\n\tFsMonitor = ./run\r\n",
            "\u{feff}[core]\nfsmonitor=./run\n",
            "[filter.x]\nclean = ./run\n",
            "[filter \"a \\\"b\"]\nprocess = ./run\n",
            "[include]\npath = other\n",
            "[includeIf \"onbranch:x\"]\npath = other\n",
            "[credential]\nhelper\n",
            "[broken\n",
        ] {
            assert!(text_may_name(naming.as_bytes()), "{naming}");
        }
    }

    #[test]
    fn a_listing_shows_control_characters() {
        let found = programs(&[("local", "filter.x.clean", "a\\b\nfilter.y.clean = c")]);
        assert_eq!(found.listing(), "filter.x.clean = a\\\\b\\nfilter.y.clean = c\n");
    }

    #[test]
    fn a_read_takes_the_users_own_value_or_none() -> Result<(), GitError> {
        let found = programs(&[
            ("global", "core.sshcommand", "ssh -4"),
            ("global", "credential.helper", "store"),
            ("local", "core.sshcommand", "./run"),
            ("local", "credential.https://x.helper", "./run"),
            ("local", "filter.a=b.smudge", "./run"),
            ("local", "diff.x.textconv", "./run"),
        ]);
        let inv = found.without(&Invocation::read([
            "show",
            "--ext-diff",
            "HEAD",
            "--",
            "--textconv",
        ]))?;
        let args = argv(&inv);
        let set: Vec<(String, String)> = args
            .iter()
            .filter_map(|arg| {
                let (key, variable) = arg.strip_prefix("--config-env=")?.rsplit_once('=')?;
                let value = inv
                    .variables()
                    .iter()
                    .find(|(name, _)| name == variable)?
                    .1
                    .as_ref()?;
                Some((key.to_owned(), value.to_string_lossy().into_owned()))
            })
            .collect();
        let expected = [
            ("core.sshcommand", "ssh -4"),
            ("credential.helper", ""),
            ("credential.helper", "store"),
            ("filter.a=b.clean", ""),
            ("filter.a=b.smudge", ""),
            ("filter.a=b.process", ""),
            ("filter.a=b.required", "false"),
            ("diff.x.textconv", "cat"),
        ];
        assert_eq!(set, expected.map(|(k, v)| (k.to_owned(), v.to_owned())));
        assert!(
            args.ends_with(
                &[
                    "show",
                    "--no-ext-diff",
                    "--no-textconv",
                    "HEAD",
                    "--",
                    "--textconv"
                ]
                .map(str::to_owned)
            ),
            "{args:?}"
        );
        Ok(())
    }

    #[test]
    fn commands_that_need_a_program_are_refused() {
        let found = programs(&[
            ("local", "filter.x.clean", "./run"),
            ("local", "core.sshcommand", "./run"),
            ("local", "merge.y.driver", "./run"),
            ("local", "submodule.lib.update", "!run"),
        ]);
        let refused =
            |classes, args: &[&str]| match found.without(&Invocation::new(classes, args.iter().copied())) {
                Ok(_) => String::new(),
                Err(GitError::Untrusted { names }) => names.to_string(),
                Err(other) => panic!("{other}"),
            };
        assert_eq!(refused(Classes::INDEX, &["add", "-u", "."]), "filter.x.clean");
        assert_eq!(
            refused(Classes::READ, &["hash-object", "--path", "a", "--stdin"]),
            "filter.x.clean"
        );
        assert_eq!(refused(Classes::READ, &["hash-object", "--no-filters", "a"]), "");
        assert_eq!(refused(Classes::READ_INDEX, &["status"]), "");
        assert_eq!(refused(Classes::REFS, &["branch", "new"]), "");
        assert_eq!(
            refused(Classes::NETWORK | Classes::REFS, &["fetch"]),
            "core.sshcommand"
        );
        assert_eq!(refused(Classes::NETWORK, &["mergetool"]), "");
        assert_eq!(
            refused(Classes::READ, &["ls-remote", "origin"]),
            "core.sshcommand"
        );
        assert_eq!(
            refused(Classes::INDEX | Classes::WORKTREE, &["merge", "topic"]),
            "filter.x.clean, merge.y.driver"
        );
        assert_eq!(
            refused(Classes::SUBMODULES, &["submodule", "update"]),
            "submodule.lib.update"
        );
    }

    #[test]
    fn run_git_keeps_the_required_programs() {
        use crate::NetworkOp;

        let script = NetworkOp::foreach(["submodule", "foreach", "pwd"].map(OsString::from).to_vec());
        for (key, value, args) in [
            ("core.sshcommand", "ssh -i work", vec!["push", "origin"]),
            (
                "submodule.lib.update",
                "!run",
                vec!["-C", "src", "submodule", "update"],
            ),
        ] {
            let found = programs(&[("local", key, value)]);
            let op =
                NetworkOp::user_command(Classes::WORKTREE, args.into_iter().map(OsString::from).collect());
            assert!(matches!(
                found.without(op.invocation()),
                Err(GitError::Untrusted { names }) if &*names == key
            ));
            let run = NetworkOp::user_command(Classes::WORKTREE, script.invocation().args().to_vec());
            assert!(matches!(
                found.without(run.invocation()),
                Err(GitError::Untrusted { .. })
            ));
            assert!(found.without(script.invocation()).is_ok());
        }
    }

    #[test]
    fn hooks_are_left_out_of_neds_own_commands_only() -> Result<(), GitError> {
        let found = programs(&[
            ("local", "hook.log.event", "reference-transaction"),
            ("local", "hook.log.command", "./run"),
            ("local", "hook.lint.event", "pre-commit"),
            ("local", "hook.lint.command", "./run"),
        ]);
        assert_eq!(found.keys(), ["hook.log.command"]);
        let options = |classes, word| -> Result<usize, GitError> {
            let inv = found.without(&Invocation::new(classes, [word]))?;
            Ok(argv(&inv)
                .iter()
                .filter(|a| a.starts_with("--config-env=hook.log.enabled"))
                .count())
        };
        assert_eq!(options(Classes::REFS, "update-ref")?, 1);
        assert_eq!(options(Classes::REFS, "branch")?, 0);
        Ok(())
    }

    #[test]
    fn a_hooks_directory_the_repository_names_is_skipped_unseen() -> Result<(), GitError> {
        let found = programs(&[
            ("global", "core.hookspath", "~/hooks"),
            ("local", "core.hookspath", ".husky"),
        ]);
        assert!(found.is_empty(), "no hook of ned's own commands was found");
        let skips = |classes, word| -> Result<bool, GitError> {
            let inv = Invocation::new(classes, [word]);
            Ok(argv(&*found.unasked(&inv)?)
                .iter()
                .any(|a| a.starts_with("--config-env=core.hookspath=")))
        };
        assert!(skips(Classes::REFS, "update-ref")?);
        assert!(!skips(Classes::REFS, "commit")?);
        let private = |cmd| Invocation::new(Classes::INDEX, [cmd]).env("GIT_INDEX_FILE", Some("temp".into()));
        assert!(matches!(found.unasked(&private("read-tree"))?, Cow::Owned(_)));
        assert!(matches!(found.unasked(&private("commit"))?, Cow::Borrowed(_)));
        let users = programs(&[("global", "core.hookspath", "~/hooks")]);
        let inv = Invocation::new(Classes::REFS, ["update-ref"]);
        assert!(matches!(users.unasked(&inv)?, Cow::Borrowed(_)));
        Ok(())
    }

    #[test]
    fn a_hosts_listing_must_be_whole() {
        let hex = |text: &str| text.bytes().map(|b| format!("{b:02x}")).collect::<String>();
        let whole = "module\0\0local\0file:.git/config\0core.fsmonitor\n./run\0module\0lib/\0";
        assert_eq!(
            from_host(&hex(whole)).map(|(p, paths)| (p.keys(), paths)),
            Ok((
                vec!["core.fsmonitor".to_owned()],
                BTreeSet::from(["lib".to_owned()])
            ))
        );
        assert!(from_host("").is_err());
        assert!(from_host(&hex("module\0\0failed\0")).is_err());
        assert!(from_host(&hex("module\0\0local\0")).is_err());
    }
}
