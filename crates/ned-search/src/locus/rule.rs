// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A rule's regex is in Rust syntax, compiled with `multi_line`. Its groups are named by role — `file`,
//! `line`, `col`, `eline`, `ecol`, `warn`, `info`. A role `R` also takes the groups `R_2`, `R_3`…
//! for alternative branches of the pattern. The first that participates wins.
//! The link and highlights can use any named group, such as `link`, by its exact name.

use std::sync::{Arc, LazyLock, OnceLock};

use ned_base::{ColumnUnit, ErrorKind, Kinded};
use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use regex_automata::{meta, nfa::thompson::WhichCaptures};
use regex_syntax::hir::{Hir, HirKind, Look};

use super::builtin::{BUILTIN, Builtin};
use crate::regex::syntax;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn level(self) -> u8 {
        match self {
            Severity::Info => 0,
            Severity::Warning => 1,
            Severity::Error => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnSource {
    Group,
    /// The display column of the match's end (javac's caret line).
    CurrentColumn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocusFace {
    Error,
    Warning,
    Info,
    Line,
    Severity,
    Default,
    /// Shown as `:` (the NUL that `grep --null` prints after a file name).
    Separator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    Emacs,
    Melpa(&'static str),
    Ned,
    Grep,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleSpec {
    pub name: String,
    pub regex: String,
    /// A fixed severity; `None` derives it: warning when `warn` matched, else info when `info` matched,
    /// else error.
    pub severity: Option<Severity>,
    /// The group whose span is the clickable message; `None` for the whole match.
    pub link: Option<String>,
    pub column: ColumnSource,
    /// Shared rules leave the unit to the command, defaulting to display columns.
    /// Set it only for a tool-specific rule, such as rustc's character columns.
    pub unit: Option<ColumnUnit>,
    /// Extra faces, by group name (`None` for the whole match).
    pub highlights: Vec<(Option<String>, LocusFace)>,
    pub origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RuleError {
    #[error("locus rule {rule}: {message}")]
    Regex { rule: String, message: String },
    #[error("locus rule {rule}: no group named {group}")]
    UnknownGroup { rule: String, group: String },
    #[error("locus rule {0} is defined twice")]
    Duplicate(String),
    #[error("too many locus rules")]
    TooManyRules,
}

impl Kinded for RuleError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

/// Try captures by numeric suffix even if the groups appear in a different order.
pub(crate) type Role = Vec<usize>;

#[derive(Clone, Debug)]
pub struct Rule {
    spec: RuleSpec,
    pub(crate) regex: Regex,
    pub(crate) file: Role,
    pub(crate) line: Role,
    pub(crate) col: Role,
    pub(crate) eline: Role,
    pub(crate) ecol: Role,
    pub(crate) warn: Role,
    pub(crate) info: Role,
    pub(crate) link: Option<usize>,
    pub(crate) highlights: Vec<(Option<usize>, LocusFace)>,
}

impl Rule {
    pub fn new(spec: RuleSpec) -> Result<Rule, RuleError> {
        let regex = RegexBuilder::new(&spec.regex)
            .multi_line(true)
            .build()
            .map_err(|e| RuleError::Regex {
                rule: spec.name.clone(),
                message: e.to_string(),
            })?;
        let role = |name: &str| role_indices(&regex, name);
        let group = |name: &str| {
            index_of(&regex, name).ok_or_else(|| RuleError::UnknownGroup {
                rule: spec.name.clone(),
                group: name.to_owned(),
            })
        };
        let link = spec.link.as_deref().map(group).transpose()?;
        let highlights = spec
            .highlights
            .iter()
            .map(|(g, face)| Ok((g.as_deref().map(group).transpose()?, *face)))
            .collect::<Result<_, RuleError>>()?;
        Ok(Rule {
            file: role("file"),
            line: role("line"),
            col: role("col"),
            eline: role("eline"),
            ecol: role("ecol"),
            warn: role("warn"),
            info: role("info"),
            link,
            highlights,
            regex,
            spec,
        })
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn spec(&self) -> &RuleSpec {
        &self.spec
    }

    fn hir(&self) -> Result<Hir, RuleError> {
        syntax::parse(self.regex.as_str(), false, true).map_err(|e| RuleError::Regex {
            rule: self.name().to_owned(),
            message: e.to_string(),
        })
    }

    /// Without a file group, inherit the preceding message's file unless a directory change intervenes.
    pub fn has_file(&self) -> bool {
        !self.file.is_empty()
    }
}

fn role_indices(regex: &Regex, name: &str) -> Role {
    let mut out: Vec<(usize, usize)> = regex
        .capture_names()
        .enumerate()
        .filter_map(|(i, n)| {
            let n = n?;
            let order = if n == name {
                1
            } else {
                n.strip_prefix(name)?
                    .strip_prefix('_')?
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 2)?
            };
            Some((order, i))
        })
        .collect();
    out.sort_unstable();
    out.into_iter().map(|(_, i)| i).collect()
}

fn index_of(regex: &Regex, name: &str) -> Option<usize> {
    regex.capture_names().position(|n| n == Some(name))
}

pub type RuleId = u16;

/// Input order sets priority. Each [`RuleId`] is an index valid only within this set.
#[derive(Debug)]
pub struct RuleSet {
    rules: Vec<Rule>,
    pub(crate) set: RegexSet,
    /// Minimum lines kept unsettled across chunk boundaries.
    pub(crate) tail_lines: usize,
    /// Unbounded rules that can still finish after the last complete line.
    partial: Option<meta::Regex>,
    /// A quiet build can release the fixed tail too. Compile this larger set only on demand.
    quiet: OnceLock<Result<Option<meta::Regex>, RuleError>>,
    /// Disable in grep buffers so matching text cannot redirect later file names.
    pub(crate) directories: bool,
}

/// The usual tail for unbounded rules. A viable prefix can extend it further.
const UNBOUNDED_REACH: usize = 16;

impl RuleSet {
    pub fn new(specs: impl IntoIterator<Item = RuleSpec>) -> Result<RuleSet, RuleError> {
        let specs = specs.into_iter();
        let limit = usize::from(RuleId::MAX) + 1;
        if specs.size_hint().0 > limit {
            return Err(RuleError::TooManyRules);
        }
        let mut rules: Vec<Rule> = Vec::new();
        for spec in specs {
            if rules.len() == limit {
                return Err(RuleError::TooManyRules);
            }
            if rules.iter().any(|r| r.spec.name == spec.name) {
                return Err(RuleError::Duplicate(spec.name));
            }
            rules.push(Rule::new(spec)?);
        }
        let set = RegexSetBuilder::new(rules.iter().map(|r| r.regex.as_str()))
            .multi_line(true)
            .build()
            .map_err(|e| RuleError::Regex {
                rule: "(the set of all rules)".to_owned(),
                message: e.to_string(),
            })?;
        let mut tail_lines = 1;
        let mut prefixes = Vec::new();
        for rule in &rules {
            let hir = rule.hir()?;
            let reach = syntax::max_newlines(&hir);
            tail_lines = tail_lines.max(reach.unwrap_or(UNBOUNDED_REACH).saturating_add(1));
            if reach.is_none()
                && let Some(prefix) = line_prefix(&hir)
            {
                prefixes.push(prefix);
            }
        }
        Ok(RuleSet {
            rules,
            set,
            tail_lines,
            partial: prefix_regex(prefixes)?,
            quiet: OnceLock::new(),
            directories: true,
        })
    }

    /// Earliest suffix of complete lines that can continue into another chunk.
    pub(crate) fn partial_start(&self, text: &str) -> Option<usize> {
        self.partial.as_ref()?.find(text).map(|m| m.start())
    }

    pub(crate) fn quiet_start(&self, text: &str) -> Option<usize> {
        let prefixes = self.quiet.get_or_init(|| {
            let mut prefixes = Vec::new();
            for rule in &self.rules {
                if let Some(prefix) = line_prefix(&rule.hir()?) {
                    prefixes.push(prefix);
                }
            }
            prefix_regex(prefixes)
        });
        match prefixes {
            Ok(re) => re.as_ref()?.find(text).map(|m| m.start()),
            // A custom rule can exceed the regex budget. Leave this window for streaming.
            Err(_) => Some(0),
        }
    }

    /// Whether to follow `make`'s entering and leaving directory messages.
    pub fn directories(&self) -> bool {
        self.directories
    }

    pub fn builtin() -> Arc<RuleSet> {
        static SET: LazyLock<Arc<RuleSet>> = LazyLock::new(|| Arc::new(builtin_set(compilation_rule)));
        Arc::clone(&SET)
    }

    pub fn emacs() -> Arc<RuleSet> {
        static SET: LazyLock<Arc<RuleSet>> =
            LazyLock::new(|| Arc::new(builtin_set(|b| b.origin == Origin::Emacs)));
        Arc::clone(&SET)
    }

    pub fn grep() -> Arc<RuleSet> {
        static SET: LazyLock<Arc<RuleSet>> = LazyLock::new(|| {
            let mut set = builtin_set(|b| b.origin == Origin::Grep);
            set.directories = false;
            Arc::new(set)
        });
        Arc::clone(&SET)
    }

    pub fn builtin_specs() -> impl Iterator<Item = RuleSpec> {
        BUILTIN.iter().filter(|b| compilation_rule(b)).map(Builtin::spec)
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn get(&self, id: RuleId) -> Option<&Rule> {
        self.rules.get(usize::from(id))
    }

    pub fn find(&self, name: &str) -> Option<RuleId> {
        self.rules
            .iter()
            .position(|r| r.name() == name)
            .and_then(|i| RuleId::try_from(i).ok())
    }
}

fn prefix_regex(prefixes: Vec<Hir>) -> Result<Option<meta::Regex>, RuleError> {
    Ok(if prefixes.is_empty() {
        None
    } else {
        let suffix = Hir::concat(vec![Hir::alternation(prefixes), Hir::look(Look::End)]);
        Some(
            meta::Regex::builder()
                .configure(meta::Regex::config().which_captures(WhichCaptures::Implicit))
                .build_from_hir(&suffix)
                .map_err(|e| RuleError::Regex {
                    rule: "(multiline prefixes)".into(),
                    message: e.to_string(),
                })?,
        )
    })
}

fn compilation_rule(rule: &Builtin) -> bool {
    rule.origin != Origin::Grep
}

/// A prefix of a match ending immediately after a line feed. Only such prefixes can cross
/// the parser's cuts, which are always between complete lines.
fn line_prefix(hir: &Hir) -> Option<Hir> {
    let newline = || Hir::literal(*b"\n");
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => None,
        HirKind::Class(_) => syntax::can_match_newline(hir).then(newline),
        HirKind::Literal(lit) => {
            let mut prefix = None;
            let mut end = lit.0.len();
            for i in memchr::memrchr_iter(b'\n', &lit.0) {
                prefix = Some(match prefix {
                    None => newline(),
                    Some(rest) => {
                        let next = Hir::literal(&lit.0[i..end]);
                        Hir::alternation(vec![newline(), Hir::concat(vec![next, rest])])
                    }
                });
                end = i;
            }
            prefix.map(|rest| Hir::concat(vec![Hir::literal(&lit.0[..end]), rest]))
        }
        HirKind::Capture(cap) => line_prefix(&cap.sub),
        HirKind::Alternation(parts) => {
            let choices: Vec<_> = parts.iter().filter_map(line_prefix).collect();
            (!choices.is_empty()).then(|| Hir::alternation(choices))
        }
        HirKind::Concat(parts) => {
            // Stop in this part, or match it completely and stop in a later one.
            let mut rest = None;
            for part in parts.iter().rev() {
                let later = rest.map(|suffix| Hir::concat(vec![part.clone(), suffix]));
                rest = match (line_prefix(part), later) {
                    (Some(first), Some(later)) => Some(Hir::alternation(vec![first, later])),
                    (first, later) => first.or(later),
                };
            }
            rest
        }
        HirKind::Repetition(rep) => {
            // Any number of complete iterations before the one containing the cut.
            let prefix = line_prefix(&rep.sub)?;
            let mut before = rep.clone();
            before.min = 0;
            before.max = rep.max.map(|max| max.saturating_sub(1));
            Some(Hir::concat(vec![Hir::repetition(before), prefix]))
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "the built-in table compiles; a unit test checks every rule"
)]
fn builtin_set(keep: impl Fn(&Builtin) -> bool) -> RuleSet {
    RuleSet::new(BUILTIN.iter().filter(|b| keep(b)).map(Builtin::spec)).expect("built-in locus rules compile")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_rules_are_validated() {
        let spec = |regex: &str, link: Option<&str>| RuleSpec {
            name: "mine".to_owned(),
            regex: regex.to_owned(),
            severity: None,
            link: link.map(str::to_owned),
            column: ColumnSource::Group,
            unit: None,
            highlights: Vec::new(),
            origin: Origin::User,
        };
        assert!(matches!(Rule::new(spec("(", None)), Err(RuleError::Regex { .. })));
        assert!(matches!(
            Rule::new(spec("(?P<file>x)", Some("nope"))),
            Err(RuleError::UnknownGroup { .. })
        ));
        let twice = RuleSet::new([spec("a", None), spec("b", None)]);
        assert_eq!(twice.err(), Some(RuleError::Duplicate("mine".to_owned())));
    }
}
