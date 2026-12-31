// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compilation requests and output rules. A leading `cd` changes the base for relative file names.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use ned_core::command::args::{ArgValue, Args};
use ned_core::editor::Editor;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::output::{after_cd, changes_directory};
pub(crate) use ned_core::shell::output::{cd_glob, starts_with_cd};
pub use ned_core::shell::output::{cd_target, first_word};
use ned_core::value::Value;
use ned_search::locus::{Rule, RuleError, RuleSpec, columns};

use crate::buffer::{COMPILATION_MODE, OutputMode};
use crate::worker::{Rules, UserRules};

pub const DEFAULT_BUFFER: &str = "compile";

/// The rule set of builds: the user's rules and the built-in ones.
pub(crate) const COMPILE_RULES: &str = "compile";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileRequest {
    pub command: Arc<str>,
    pub dir: PathBuf,
    pub buffer: Arc<str>,
    /// The project root for an automatic destination, even if two projects share a name.
    pub project: Option<PathBuf>,
    pub output: Option<ned_base::BufferId>,
    /// An explicit job profile. Otherwise the mode and project choose `compile.rich`.
    pub profile: Option<ned_proc::PtyProfile>,
    pub mode: Arc<str>,
    /// Any program can print a terminal command. Require confirmation before running it.
    pub unconfirmed: bool,
}

impl CompileRequest {
    pub fn new(command: &str, dir: PathBuf, buffer: &str) -> Self {
        Self {
            command: Arc::from(command),
            dir,
            buffer: Arc::from(buffer),
            project: None,
            output: None,
            profile: None,
            mode: Arc::from(COMPILATION_MODE),
            unconfirmed: false,
        }
    }

    pub(crate) fn automatic(
        command: &str,
        dir: PathBuf,
        project: Option<ned_core::project::ProjectRoot>,
    ) -> Self {
        let name = buffer_name(project.as_ref().map(|r| &*r.name));
        Self {
            project: project.map(|r| r.dir),
            ..Self::new(command, dir, &name)
        }
    }

    /// A local repeat stays with its output even when another buffer owns the destination.
    pub(crate) fn destination(&self, ed: &Editor, mode: OutputMode) -> Option<ned_base::BufferId> {
        self.output
            .filter(|&b| !crate::buffer::visits_file(ed, b))
            .or_else(|| mode.find(ed, &self.buffer, self.project.as_deref()))
    }

    /// Expand variables from the job environment here. `run::start` expands globs off the core.
    pub fn output_dir(&self, env: impl FnOnce() -> Vec<(OsString, OsString)>) -> PathBuf {
        if !changes_directory(&self.command) {
            return self.dir.clone();
        }
        cd_target(&self.command, &self.dir, &env()).unwrap_or_else(|| self.dir.clone())
    }

    pub(crate) fn column_unit(&self) -> Option<ned_base::ColumnUnit> {
        columns::unit_for_command(after_cd(&self.command))
    }
}

pub fn buffer_name(project: Option<&str>) -> String {
    match project {
        Some(name) => format!("compile: {name}"),
        None => DEFAULT_BUFFER.to_owned(),
    }
}

pub fn another_buffer(command: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let base = format!("compile: {}", first_word(command));
    if !is_taken(&base) {
        return base;
    }
    (2u32..)
        .map(|n| format!("{base}<{n}>"))
        .find(|name| !is_taken(name))
        .unwrap_or(base)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    /// Supplying a command skips the prompt, even when `input` is set.
    pub command: Option<Arc<str>>,
    pub input: Option<Arc<str>>,
    pub dir: Option<PathBuf>,
}

impl Overrides {
    /// Lua passes `{command, input, dir}`. A project task passes its native path after the table.
    pub fn of(args: &Args) -> Self {
        let Some(ArgValue::Value(Value::Map(map))) = args.get(0) else {
            return Self::default();
        };
        let text = |key: &str| map.get(key).and_then(Value::as_str).map(Arc::from);
        Self {
            command: text("command"),
            input: text("input"),
            dir: match args.get(1) {
                Some(ArgValue::Path(dir)) => Some(dir.clone()),
                _ => map.get("dir").and_then(Value::as_str).map(PathBuf::from),
            },
        }
    }
}

#[derive(Default)]
struct UserRuleSet {
    /// Newest first, including rules hidden by a later unit.
    definitions: Vec<Arc<RuleSpec>>,
    current: Option<Arc<UserRules>>,
}

impl UserRuleSet {
    fn rebuild(&mut self) {
        let mut seen = HashSet::new();
        let specs: Vec<_> = self
            .definitions
            .iter()
            .filter(|s| seen.insert(s.name.as_str()))
            .map(|s| (**s).clone())
            .collect();
        self.current = (!specs.is_empty()).then(|| Arc::new(UserRules::new(specs)));
    }
}

pub(crate) fn rule_set(ed: &Editor, name: &str) -> Option<Rules> {
    match name {
        COMPILE_RULES => Some(user_rules(ed).map_or(Rules::Builtin, Rules::User)),
        "grep" => Some(Rules::Grep),
        "emacs" => Some(Rules::Emacs),
        _ => None,
    }
}

/// New outputs try this rule before built-ins. Validate it before replacing a rule of the same name.
/// The full set compiles off the core.
pub fn add_rule(ed: &mut Editor, spec: RuleSpec) -> Result<(), RuleError> {
    register_rule(ed, spec, None)
}

pub(crate) fn register_rule(
    ed: &mut Editor,
    spec: RuleSpec,
    unit: Option<ned_base::UnitId>,
) -> Result<(), RuleError> {
    Rule::new(spec.clone())?;
    let user = ed.ext.get_or_default::<UserRuleSet>();
    if unit.is_none() {
        user.definitions.retain(|s| s.name != spec.name);
    }
    let spec = Arc::new(spec);
    user.definitions.insert(0, Arc::clone(&spec));
    user.rebuild();
    if let Some(unit) = unit {
        ed.units.record(
            unit,
            Box::new(move |cx| {
                let user = cx.editor().ext.get_or_default::<UserRuleSet>();
                user.definitions.retain(|s| !Arc::ptr_eq(s, &spec));
                user.rebuild();
                ned_lua::unit::apply_after_reload(cx, "compile.rule", crate::lua::prebuild_rules);
            }),
        );
    }
    Ok(())
}

pub(crate) fn user_rules(ed: &Editor) -> Option<Arc<UserRules>> {
    ed.ext.get::<UserRuleSet>().and_then(|user| user.current.clone())
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_before_a_dash_is_expanded_before_checking_cd_options() {
        let command = r#"cd "${BUILD}-debug" && gcc main.c"#;
        let request = CompileRequest::new(command, "/work".into(), "compile");
        assert_eq!(first_word(command), "gcc");
        assert_eq!(request.column_unit(), Some(columns::DISPLAY8));
        assert_eq!(
            request.output_dir(|| vec![("BUILD".into(), "out".into())]),
            request.dir.join("out-debug")
        );
        assert_eq!(request.output_dir(Vec::new), request.dir);
        assert_eq!(first_word("cd - && gcc main.c"), "cd");
    }
}
