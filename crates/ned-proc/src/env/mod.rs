// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build child environments from a fixed startup snapshot. Scrub only that base.
//! Context exports override user settings, then the PTY profile and job overrides take precedence.
//! Empty `PATH` entries search the working directory, which may be untrusted. Only terminals,
//! agents and compilations keep them.

mod scrub;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use ned_platform::env::same_name;
pub use ned_platform::env::var;

use parking_lot::RwLock;

use crate::spec::{ChildContext, PtyProfile};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Reach(u8);

impl Reach {
    /// Every child ned runs for itself (not an application it opens for the user).
    pub const ALL: Reach = Reach::of(&[
        ChildContext::Term,
        ChildContext::Agent,
        ChildContext::Compile,
        ChildContext::Job,
        ChildContext::Git,
        ChildContext::Lsp,
        ChildContext::Login,
    ]);

    pub const TERMINALS: Reach = Reach::of(&[ChildContext::Term, ChildContext::Agent]);

    const USERS_PATH: Reach = Reach::of(&[ChildContext::Term, ChildContext::Agent, ChildContext::Compile]);

    pub const fn of(contexts: &[ChildContext]) -> Reach {
        let mut bits = 0;
        let mut i = 0;
        while i < contexts.len() {
            bits |= Reach::bit(contexts[i]);
            i += 1;
        }
        Reach(bits)
    }

    pub const fn contains(self, context: ChildContext) -> bool {
        self.0 & Reach::bit(context) != 0
    }

    const fn bit(context: ChildContext) -> u8 {
        1 << context as u8
    }
}

#[derive(Clone)]
struct Export {
    name: OsString,
    value: OsString,
    reach: Reach,
}

#[derive(Clone)]
struct SessionVar {
    name: OsString,
    value: Option<OsString>,
    at: u64,
}

/// The option's setting of `name` in `list`: `Some(Some(value))` set, `Some(None)` removed, `None` none.
fn find(list: &[(OsString, Option<OsString>)], name: &OsStr) -> Option<Option<OsString>> {
    list.iter()
        .rev()
        .find(|(set, _)| same_name(set, name))
        .map(|(_, value)| value.clone())
}

/// Compare effective settings because an option can name a variable twice.
fn changed_names<'a>(
    old: &'a [(OsString, Option<OsString>)],
    new: &'a [(OsString, Option<OsString>)],
) -> impl Iterator<Item = &'a OsString> {
    old.iter()
        .chain(new)
        .map(|(name, _)| name)
        .filter(|name| find(old, name) != find(new, name))
}

#[derive(Clone)]
struct Batch {
    depth: usize,
    before: Vec<(OsString, Option<OsString>)>,
    began: u64,
    changed: Vec<(OsString, u64)>,
}

#[must_use = "the batch ends when the guard drops"]
pub struct OptionBatch(Arc<EnvPolicy>);

impl Drop for OptionBatch {
    fn drop(&mut self) {
        self.0.end_option_batch();
    }
}

#[derive(Clone, Default)]
struct Layers {
    option: Vec<(OsString, Option<OsString>)>,
    /// Session settings from `ned.env.set`, one per variable.
    user: Vec<SessionVar>,
    /// Counts the changes of the option and the session settings, to order them.
    clock: u64,
    batch: Option<Batch>,
    exports: Vec<Export>,
    path_prefixes: Vec<(OsString, Reach)>,
    exec_path: (Vec<OsString>, Vec<OsString>),
    programs: BTreeMap<OsString, OsString>,
}

impl Layers {
    fn session_var(&self, name: &OsStr) -> Option<Option<OsString>> {
        self.user
            .iter()
            .find(|var| same_name(&var.name, name))
            .map(|var| var.value.clone())
    }
}

/// Keep secrets out of `Debug`, including variable names.
#[derive(Default)]
pub struct EnvPolicy {
    base: Vec<(OsString, OsString)>,
    layers: RwLock<Layers>,
}

impl Clone for EnvPolicy {
    fn clone(&self) -> Self {
        let mut layers = self.layers.read().clone();
        // The batch guard belongs to the original policy alone.
        layers.batch = None;
        Self {
            base: self.base.clone(),
            layers: RwLock::new(layers),
        }
    }
}

impl fmt::Debug for EnvPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvPolicy")
            .field("base_variables", &self.base.len())
            .finish()
    }
}

impl EnvPolicy {
    pub fn new(base: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self {
            base: base.into_iter().collect(),
            layers: RwLock::new(Layers::default()),
        }
    }

    pub fn from_process() -> Self {
        Self::new(std::env::vars_os())
    }

    /// The base environment before scrubbing.
    pub fn base(&self) -> &[(OsString, OsString)] {
        &self.base
    }

    /// `None` hides even the base value until the option changes this name or the session setting clears.
    pub fn set_user_var(&self, name: impl Into<OsString>, value: Option<OsString>) {
        let name = name.into();
        let mut layers = self.layers.write();
        layers.clock += 1;
        let at = layers.clock;
        if let Some(held) = layers.user.iter_mut().find(|var| same_name(&var.name, &name)) {
            held.value = value;
            held.at = at;
        } else {
            layers.user.push(SessionVar { name, value, at });
        }
    }

    /// Restores the option's value, falling back to the base.
    pub fn clear_user_var(&self, name: &OsStr) {
        self.layers.write().user.retain(|var| !same_name(&var.name, name));
    }

    /// Only names whose option settings change lose their session overrides.
    pub fn set_option_vars(&self, vars: Vec<(OsString, Option<OsString>)>) {
        let mut guard = self.layers.write();
        let layers = &mut *guard;
        layers.clock += 1;
        let now = layers.clock;
        let changed: Vec<OsString> = changed_names(&layers.option, &vars).cloned().collect();
        match &mut layers.batch {
            Some(batch) => {
                for name in changed {
                    match batch.changed.iter_mut().find(|(set, _)| same_name(set, &name)) {
                        Some(change) => change.1 = now,
                        None => batch.changed.push((name, now)),
                    }
                }
            }
            None => layers
                .user
                .retain(|var| !changed.iter().any(|name| same_name(name, &var.name))),
        }
        layers.option = vars;
    }

    /// `settings.reload` rolls options back before reapplying them. Only net changes in the outermost
    /// batch override earlier session settings. For writes inside the batch the last change wins.
    pub fn option_batch(self: &Arc<Self>) -> OptionBatch {
        let mut guard = self.layers.write();
        let layers = &mut *guard;
        match &mut layers.batch {
            Some(batch) => batch.depth += 1,
            None => {
                layers.batch = Some(Batch {
                    depth: 1,
                    before: layers.option.clone(),
                    began: layers.clock,
                    changed: Vec::new(),
                });
            }
        }
        OptionBatch(Arc::clone(self))
    }

    fn end_option_batch(&self) {
        let mut guard = self.layers.write();
        let layers = &mut *guard;
        let Some(batch) = &mut layers.batch else {
            return;
        };
        batch.depth -= 1;
        if batch.depth > 0 {
            return;
        }
        let Some(batch) = layers.batch.take() else {
            return;
        };
        let option = &layers.option;
        layers.user.retain(|var| {
            let Some(&(_, changed_at)) = batch.changed.iter().find(|(name, _)| same_name(name, &var.name))
            else {
                return true;
            };
            let before_batch = var.at <= batch.began;
            let net = find(&batch.before, &var.name) != find(option, &var.name);
            !(var.at < changed_at && (net || !before_batch))
        });
    }

    /// Whether ned can prompt for Git over SSH or the caller specified its own SSH program.
    pub(crate) fn git_ssh_configured(&self, extra: &[(OsString, Option<OsString>)]) -> bool {
        if self
            .layers
            .read()
            .exports
            .iter()
            .any(|e| e.reach.contains(ChildContext::Git) && e.name == "SSH_ASKPASS")
        {
            return true;
        }
        let env = self.build(ChildContext::Git, extra);
        ["GIT_SSH_COMMAND", "GIT_SSH"]
            .iter()
            .any(|key| ned_platform::env::var(&env, key).is_some())
    }

    /// `Some(None)` removes the variable. `None` leaves it to the base.
    pub fn user_value(&self, name: &OsStr) -> Option<Option<OsString>> {
        let layers = self.layers.read();
        layers.session_var(name).or_else(|| find(&layers.option, name))
    }

    /// The last session write to this name, even when it set the same value again.
    pub fn session_revision(&self, name: &OsStr) -> Option<u64> {
        self.layers
            .read()
            .user
            .iter()
            .find(|var| same_name(&var.name, name))
            .map(|var| var.at)
    }

    /// Session settings alone. See [`Self::user_value`] for the result over `env.vars`.
    pub fn session_var(&self, name: &OsStr) -> Option<Option<OsString>> {
        self.layers.read().session_var(name)
    }

    pub fn export(&self, name: impl Into<OsString>, value: Option<OsString>, reach: Reach) {
        let name = name.into();
        let mut layers = self.layers.write();
        layers.exports.retain(|export| export.name != name);
        if let Some(value) = value {
            layers.exports.push(Export { name, value, reach });
        }
    }

    /// `None` withdraws the directory from the feature's `PATH` additions.
    pub fn prepend_path(&self, dir: impl Into<OsString>, reach: Option<Reach>) {
        let dir = dir.into();
        let mut layers = self.layers.write();
        layers.path_prefixes.retain(|(set, _)| *set != dir);
        if let Some(reach) = reach {
            layers.path_prefixes.push((dir, reach));
        }
    }

    /// Prepended directories move to the front. Appended directories already in `PATH` stay in place.
    pub fn set_exec_path(&self, prepend: Vec<OsString>, append: Vec<OsString>) {
        self.layers.write().exec_path = (prepend, append);
    }

    /// Excludes directories added by [`Self::set_exec_path`] and features.
    pub fn user_path(&self) -> Option<OsString> {
        self.user_value(OsStr::new("PATH"))
            .unwrap_or_else(|| var(&self.base, "PATH").map(OsStr::to_owned))
    }

    pub fn set_program(&self, name: impl Into<OsString>, program: Option<OsString>) {
        let name = name.into();
        let mut layers = self.layers.write();
        match program {
            Some(program) => layers.programs.insert(name, program),
            None => layers.programs.remove(&name),
        };
    }

    /// Falls back to `name`, looked up in the child's `PATH`.
    pub fn program(&self, name: &OsStr) -> OsString {
        self.layers
            .read()
            .programs
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    }

    pub fn build(
        &self,
        context: ChildContext,
        extra: &[(OsString, Option<OsString>)],
    ) -> Vec<(OsString, OsString)> {
        self.layered(context, None, extra)
    }

    pub fn build_for_pty(
        &self,
        context: ChildContext,
        profile: PtyProfile,
        extra: &[(OsString, Option<OsString>)],
    ) -> Vec<(OsString, OsString)> {
        self.layered(context, Some(profile), extra)
    }

    fn layered(
        &self,
        context: ChildContext,
        profile: Option<PtyProfile>,
        extra: &[(OsString, Option<OsString>)],
    ) -> Vec<(OsString, OsString)> {
        let mut env = Env::default();
        for (name, value) in &self.base {
            if !scrub::scrubbed(name.as_encoded_bytes(), context) {
                env.set(name, value);
            }
        }
        let layers = self.layers.read();
        for (name, value) in &layers.option {
            env.apply(name, value.as_deref());
        }
        for var in &layers.user {
            env.apply(&var.name, var.value.as_deref());
        }
        let (prepend, append) = &layers.exec_path;
        if !prepend.is_empty() || !append.is_empty() {
            env.edit_path(prepend, append);
        }
        context_exports(&mut env, context);
        let mut askpass_exported = false;
        for export in layers.exports.iter().filter(|e| e.reach.contains(context)) {
            env.set(&export.name, &export.value);
            askpass_exported |= export.name == "SSH_ASKPASS";
        }
        for (dir, _) in layers
            .path_prefixes
            .iter()
            .filter(|(_, reach)| reach.contains(context))
        {
            env.prepend_path(dir);
        }
        drop(layers);
        // Only force ned's helper. Forcing an inherited askpass would bypass a compilation's terminal.
        if !Reach::TERMINALS.contains(context) && askpass_exported {
            env.set("SSH_ASKPASS_REQUIRE", "force");
        }
        if let Some(profile) = profile {
            terminal_profile(&mut env, profile);
        }
        for (name, value) in extra {
            env.apply(name, value.as_deref());
        }
        if !Reach::USERS_PATH.contains(context) {
            env.drop_empty_path_entries();
        }
        env.into_vec()
    }
}

fn context_name(context: ChildContext) -> &'static str {
    match context {
        ChildContext::Term => "term",
        ChildContext::Agent => "agent",
        ChildContext::Compile => "compile",
        ChildContext::Job | ChildContext::Lsp => "job",
        ChildContext::Login => "login",
        ChildContext::Git => "git",
        ChildContext::External => "external",
    }
}

fn context_exports(env: &mut Env, context: ChildContext) {
    match context {
        ChildContext::Term | ChildContext::Agent | ChildContext::Login => {
            terminal_profile(env, PtyProfile::Xterm256);
            env.set("TERM_PROGRAM", "ned");
            env.set("TERM_PROGRAM_VERSION", VERSION);
            // fish repaints on resize unless it knows the terminal reflows. ned's terminals do.
            if !env.has("fish_handle_reflow") {
                env.set("fish_handle_reflow", "0");
            }
        }
        ChildContext::Compile => {
            terminal_profile(env, PtyProfile::Dumb);
            env.set("PAGER", "");
            env.set("GIT_PAGER", "cat");
        }
        // The outer terminal's capabilities don't apply to pipes.
        ChildContext::Job | ChildContext::Git | ChildContext::Lsp => terminal_profile(env, PtyProfile::Dumb),
        // An external application can outlive the helpers these exports point to.
        ChildContext::External => return,
    }
    env.set("INSIDE_NED", format!("{VERSION},{}", context_name(context)));
    // Terminals, agents and logins can ask for credentials in the terminal.
    if !Reach::TERMINALS.contains(context) && context != ChildContext::Login {
        env.set("GIT_TERMINAL_PROMPT", "0");
    }
}

fn terminal_profile(env: &mut Env, profile: PtyProfile) {
    match profile {
        PtyProfile::Dumb => {
            env.set("TERM", "dumb");
            env.remove("COLORTERM");
        }
        PtyProfile::Xterm256 => {
            env.set("TERM", "xterm-256color");
            env.set("COLORTERM", "truecolor");
        }
    }
}

/// On Windows, replacing `Path` with `PATH` must preserve the original spelling.
#[derive(Default)]
struct Env(BTreeMap<OsString, OsString>);

impl Env {
    fn held(&self, name: &OsStr) -> OsString {
        if ned_platform::RUNNING_ON_WINDOWS
            && let Some(held) = self.0.keys().find(|held| same_name(held, name))
        {
            return held.clone();
        }
        name.to_owned()
    }

    fn set(&mut self, name: impl AsRef<OsStr>, value: impl Into<OsString>) {
        let name = self.held(name.as_ref());
        self.0.insert(name, value.into());
    }

    fn remove(&mut self, name: impl AsRef<OsStr>) {
        let name = self.held(name.as_ref());
        self.0.remove(&name);
    }

    fn get(&self, name: &str) -> Option<&OsString> {
        self.0.get(&self.held(OsStr::new(name)))
    }

    fn apply(&mut self, name: &OsStr, value: Option<&OsStr>) {
        match value {
            Some(value) => self.set(name, value),
            None => self.remove(name),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    fn prepend_path(&mut self, dir: &OsStr) {
        let path = match self.get("PATH").filter(|path| !path.is_empty()) {
            Some(rest) => {
                let mut path = dir.to_owned();
                path.push(if ned_platform::RUNNING_ON_WINDOWS {
                    ";"
                } else {
                    ":"
                });
                path.push(rest);
                path
            }
            None => dir.to_owned(),
        };
        self.set("PATH", path);
    }

    fn edit_path(&mut self, prepend: &[OsString], append: &[OsString]) {
        let path = self.get("PATH").cloned().unwrap_or_default();
        let before: Vec<PathBuf> = prepend.iter().map(PathBuf::from).collect();
        let mut dirs: Vec<PathBuf> = Vec::new();
        for dir in &before {
            if !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        dirs.extend(std::env::split_paths(&path).filter(|dir| !path.is_empty() && !before.contains(dir)));
        for dir in append.iter().map(PathBuf::from) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        // A directory containing the path separator can make join_paths reject the whole list.
        dirs.retain(|dir| std::env::join_paths([dir]).is_ok());
        if let Ok(path) = std::env::join_paths(dirs) {
            self.set("PATH", path);
        }
    }

    fn drop_empty_path_entries(&mut self) {
        let Some(path) = self.get("PATH") else {
            return;
        };
        let (dirs, empty): (Vec<PathBuf>, Vec<PathBuf>) =
            std::env::split_paths(path).partition(|dir| !dir.as_os_str().is_empty());
        if !empty.is_empty()
            && let Ok(path) = std::env::join_paths(dirs)
        {
            self.set("PATH", path);
        }
    }

    fn into_vec(self) -> Vec<(OsString, OsString)> {
        self.0.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(env: &[(OsString, OsString)], name: &str) -> Option<String> {
        env.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.to_string_lossy().into_owned())
    }

    fn policy(base: &[(&str, &str)]) -> EnvPolicy {
        EnvPolicy::new(base.iter().map(|(n, v)| (OsString::from(n), OsString::from(v))))
    }

    #[test]
    fn only_the_users_own_shells_keep_an_empty_path_entry() {
        let joined = |dirs: &[&str]| {
            let path = std::env::join_paths(dirs).expect("a search path");
            path.into_string().expect("UTF-8")
        };
        let clean = joined(&["/one", "/two"]);
        for dirs in [
            &["/one", "/two", ""][..],
            &["", "/one", "/two"],
            &["/one", "", "", "/two"],
            &["/one", "/two"],
        ] {
            let given = joined(dirs);
            let env = policy(&[("PATH", &given)]);
            let path = |context| var(&env.build(context, &[]), "PATH");
            for context in [
                ChildContext::Job,
                ChildContext::Git,
                ChildContext::Lsp,
                ChildContext::External,
            ] {
                assert_eq!(
                    path(context).as_deref(),
                    Some(clean.as_str()),
                    "{context:?} {given}"
                );
            }
            for context in [ChildContext::Term, ChildContext::Agent, ChildContext::Compile] {
                assert_eq!(path(context).as_deref(), Some(given.as_str()), "{context:?}");
            }
            let own = [(OsString::from("PATH"), Some(OsString::from(&given)))];
            let env = policy(&[]).build(ChildContext::Job, &own);
            assert_eq!(
                var(&env, "PATH").as_deref(),
                Some(clean.as_str()),
                "the job's own"
            );
        }
    }

    #[test]
    fn a_name_is_one_variable_whatever_its_case_on_windows() {
        if !ned_platform::RUNNING_ON_WINDOWS {
            return;
        }
        let policy = policy(&[
            ("Path", r"C:\Windows\system32"),
            ("ComSpec", r"C:\Windows\system32\cmd.exe"),
        ]);
        policy.prepend_path(r"C:\ned\bin", Some(Reach::ALL));
        let env = policy.build(ChildContext::Job, &[]);
        let paths: Vec<&OsString> = env
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| v)
            .collect();
        assert_eq!(
            paths,
            [&OsString::from(r"C:\ned\bin;C:\Windows\system32")],
            "one PATH, its spelling kept"
        );
        assert!(env.iter().any(|(name, _)| name == "Path"));
        policy.set_user_var("COMSPEC", Some("pwsh".into()));
        assert_eq!(
            policy.session_var(OsStr::new("ComSpec")),
            Some(Some(OsString::from("pwsh")))
        );
        assert_eq!(
            ned_platform::env::var(&policy.build(ChildContext::Job, &[]), "comspec"),
            Some(OsStr::new("pwsh")),
            "a name of the platform's matches without case"
        );
    }

    #[test]
    fn a_login_gets_a_real_terminal_without_the_exports_of_terminals() {
        let policy = policy(&[]);
        policy.export("CLAUDE_CODE_SSE_PORT", Some("4242".into()), Reach::TERMINALS);
        policy.export("NED_SOCKET", Some("/run/ned.sock".into()), Reach::ALL);
        let env = policy.build(ChildContext::Login, &[]);
        assert_eq!(var(&env, "TERM").as_deref(), Some("xterm-256color"));
        assert_eq!(var(&env, "INSIDE_NED"), Some(format!("{VERSION},login")));
        assert!(var(&env, "CLAUDE_CODE_SSE_PORT").is_none());
        assert!(var(&env, "NED_SOCKET").is_some());
        assert!(
            var(&env, "GIT_TERMINAL_PROMPT").is_none(),
            "a login may ask in its terminal"
        );
    }

    #[test]
    fn git_drops_the_launching_repository_but_accepts_a_private_index() {
        let base = [
            ("GIT_DIR", "outer"),
            ("GIT_INDEX_FILE", "other"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.worktree"),
            ("GIT_CONFIG_VALUE_0", "elsewhere"),
            ("GIT_PREFIX", "dir/"),
            ("GIT_NAMESPACE", "other"),
        ];
        let policy = policy(&base);
        let git = policy.build(ChildContext::Git, &[]);
        for (name, _) in base {
            assert_eq!(var(&git, name), None, "{name}");
        }
        let index = vars(&[("GIT_INDEX_FILE", Some("private"))]);
        assert_eq!(
            var(&policy.build(ChildContext::Git, &index), "GIT_INDEX_FILE").as_deref(),
            Some("private")
        );
        assert_eq!(
            var(&policy.build(ChildContext::Term, &[]), "GIT_DIR").as_deref(),
            Some("outer")
        );
    }

    #[test]
    fn askpass_is_forced_where_nobody_types() {
        let policy = policy(&[("SSH_ASKPASS", "/usr/lib/ssh/x11-ssh-askpass")]);
        let git = policy.build(ChildContext::Git, &[]);
        assert_eq!(
            var(&git, "SSH_ASKPASS_REQUIRE"),
            None,
            "the user's own askpass is not forced"
        );
        assert_eq!(
            var(&git, "SSH_ASKPASS").as_deref(),
            Some("/usr/lib/ssh/x11-ssh-askpass")
        );
        policy.export("SSH_ASKPASS", Some("/usr/bin/ned-askpass".into()), Reach::ALL);
        let git = policy.build(ChildContext::Git, &[]);
        assert_eq!(var(&git, "SSH_ASKPASS_REQUIRE").as_deref(), Some("force"));
        assert_eq!(var(&git, "GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        let term = policy.build(ChildContext::Term, &[]);
        assert_eq!(var(&term, "SSH_ASKPASS_REQUIRE"), None);
        assert_eq!(var(&term, "GIT_TERMINAL_PROMPT"), None);
    }

    #[test]
    fn an_opened_application_gets_the_users_variables_and_none_of_neds() {
        let policy = policy(&[("SSH_ASKPASS", "/usr/lib/ssh/x11-ssh-askpass")]);
        policy.export("SSH_ASKPASS", Some("/usr/bin/ned-askpass".into()), Reach::ALL);
        policy.export("NED_SOCKET", Some("/run/ned.sock".into()), Reach::ALL);
        policy.prepend_path("/opt/ned/helpers", Some(Reach::ALL));
        policy.set_user_var("MINE", Some("yes".into()));
        policy.set_exec_path(vec!["/my/bin".into()], Vec::new());
        let app = policy.build(ChildContext::External, &[]);
        assert_eq!(var(&app, "MINE").as_deref(), Some("yes"));
        assert_eq!(
            var(&app, "SSH_ASKPASS").as_deref(),
            Some("/usr/lib/ssh/x11-ssh-askpass")
        );
        assert!(
            var(&app, "PATH")
                .is_some_and(|path| path.starts_with("/my/bin") && !path.contains("/opt/ned/helpers"))
        );
        for name in [
            "INSIDE_NED",
            "NED_SOCKET",
            "SSH_ASKPASS_REQUIRE",
            "GIT_TERMINAL_PROMPT",
        ] {
            assert_eq!(var(&app, name), None, "{name}");
        }
    }

    fn vars(list: &[(&str, Option<&str>)]) -> Vec<(OsString, Option<OsString>)> {
        list.iter()
            .map(|(n, v)| (OsString::from(n), v.map(OsString::from)))
            .collect()
    }

    fn user(policy: &EnvPolicy, name: &str) -> Option<String> {
        var(&policy.build(ChildContext::Job, &[]), name)
    }

    #[test]
    fn a_batch_that_changes_a_name_drops_the_session_setting() {
        let policy = Arc::new(policy(&[]));
        policy.set_option_vars(vars(&[("A", Some("1")), ("B", Some("1"))]));
        policy.set_user_var("A", Some("session".into()));
        policy.set_user_var("B", Some("session".into()));
        {
            let _reload = policy.option_batch();
            policy.set_option_vars(Vec::new());
            policy.set_option_vars(vars(&[("A", Some("2")), ("B", Some("1"))]));
            policy.set_user_var("C", Some("early".into()));
            policy.set_option_vars(vars(&[("A", Some("2")), ("B", Some("1")), ("C", Some("1"))]));
            policy.set_user_var("D", Some("late".into()));
            policy.set_option_vars(vars(&[
                ("A", Some("2")),
                ("B", Some("1")),
                ("C", Some("1")),
                ("D", Some("1")),
            ]));
            policy.set_user_var("D", Some("later".into()));
        }
        assert_eq!(user(&policy, "A").as_deref(), Some("2"), "changed: the option's");
        assert_eq!(policy.session_var(OsStr::new("A")), None, "dropped for good");
        assert_eq!(
            user(&policy, "B").as_deref(),
            Some("session"),
            "unchanged: the session's"
        );
        assert_eq!(
            user(&policy, "C").as_deref(),
            Some("1"),
            "set before the option's change"
        );
        assert_eq!(user(&policy, "D").as_deref(), Some("later"), "set after it");
    }
}
