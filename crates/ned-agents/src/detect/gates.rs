// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Matcher gates for detection rules. Count gates and matchers across the whole manifest.
//! Match herdr's limits so both reject the same oversized manifests.

use std::cell::OnceCell;

use ned_core::registry::{RegisterError, Registrar};
use regex::Regex;
use serde::Deserialize;

pub const MAX_DEPTH: usize = 8;

pub const MAX_GATES: usize = 512;

pub const MAX_MATCHERS_PER_GATE: usize = 32;

pub const MAX_MATCHERS: usize = 1024;

pub const MAX_MATCHER_CHARS: usize = 512;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateSpec {
    #[serde(default)]
    pub all: Vec<GateSpec>,
    #[serde(default)]
    pub any: Vec<GateSpec>,
    #[serde(default, rename = "not")]
    pub not: Vec<GateSpec>,
    #[serde(default)]
    pub contains: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
    #[serde(default)]
    pub line_regex: Vec<String>,
}

impl GateSpec {
    fn positive(&self) -> bool {
        !self.contains.is_empty()
            || !self.regex.is_empty()
            || !self.line_regex.is_empty()
            || !self.all.is_empty()
            || !self.any.is_empty()
    }

    fn any_matcher(&self) -> bool {
        self.positive() || !self.not.is_empty()
    }

    fn matchers(&self) -> impl Iterator<Item = &String> {
        self.contains.iter().chain(&self.regex).chain(&self.line_regex)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Gate {
    all: Vec<Gate>,
    any: Vec<Gate>,
    not: Vec<Gate>,
    /// Lower-cased.
    contains: Vec<String>,
    regex: Vec<Regex>,
    line_regex: Vec<Regex>,
}

#[derive(Debug, Default)]
pub struct Budget {
    gates: usize,
    matchers: usize,
}

impl Gate {
    pub fn compile(spec: &GateSpec, depth: usize, budget: &mut Budget) -> Result<Gate, String> {
        Gate::compile_as(spec, depth, budget, false)
    }

    /// Only `not` gates may omit positive matchers. They still need at least one matcher.
    fn compile_as(spec: &GateSpec, depth: usize, budget: &mut Budget, negated: bool) -> Result<Gate, String> {
        let what = if negated { "a not gate" } else { "a gate" };
        if depth > MAX_DEPTH {
            return Err(format!("{what} nests deeper than {MAX_DEPTH}"));
        }
        budget.gates += 1;
        if budget.gates > MAX_GATES {
            return Err(format!("more than {MAX_GATES} gates"));
        }
        count_matchers(spec, budget)?;
        let complete = if negated {
            spec.any_matcher()
        } else {
            spec.positive()
        };
        if !complete {
            return Err(format!("{what} without a matcher that must match"));
        }
        let mut not = Vec::with_capacity(spec.not.len());
        for nested in &spec.not {
            if !nested.any_matcher() {
                return Err("an empty not gate".to_owned());
            }
            not.push(Gate::compile_as(nested, depth + 1, budget, true)?);
        }
        Ok(Gate {
            all: compile_all(&spec.all, depth, budget)?,
            any: compile_all(&spec.any, depth, budget)?,
            not,
            contains: spec.contains.iter().map(|n| n.to_lowercase()).collect(),
            regex: patterns(&spec.regex)?,
            line_regex: patterns(&spec.line_regex)?,
        })
    }

    pub fn matches(&self, text: &Text<'_>) -> bool {
        (self.contains.is_empty() || self.contains.iter().all(|n| text.lower().contains(n.as_str())))
            && self.regex.iter().all(|r| r.is_match(text.raw))
            && self
                .line_regex
                .iter()
                .all(|r| text.raw.lines().any(|line| r.is_match(line)))
            && self.all.iter().all(|g| g.matches(text))
            && (self.any.is_empty() || self.any.iter().any(|g| g.matches(text)))
            && !self.not.iter().any(|g| g.matches(text))
    }
}

fn compile_all(specs: &[GateSpec], depth: usize, budget: &mut Budget) -> Result<Vec<Gate>, String> {
    specs
        .iter()
        .map(|spec| Gate::compile(spec, depth + 1, budget))
        .collect()
}

pub(super) fn count_matchers(spec: &GateSpec, budget: &mut Budget) -> Result<(), String> {
    let direct = spec.matchers().count();
    if direct > MAX_MATCHERS_PER_GATE {
        return Err(format!(
            "a gate with {direct} matchers (at most {MAX_MATCHERS_PER_GATE})"
        ));
    }
    budget.matchers += direct;
    if budget.matchers > MAX_MATCHERS {
        return Err(format!("more than {MAX_MATCHERS} matchers"));
    }
    if spec.matchers().any(|m| m.chars().count() > MAX_MATCHER_CHARS) {
        return Err(format!("a matcher longer than {MAX_MATCHER_CHARS} characters"));
    }
    Ok(())
}

pub(super) fn patterns(sources: &[String]) -> Result<Vec<Regex>, String> {
    sources
        .iter()
        .map(|source| Regex::new(source).map_err(|err| format!("pattern {source:?}: {err}")))
        .collect()
}

#[derive(Debug)]
pub struct Text<'a> {
    raw: &'a str,
    lower: OnceCell<String>,
}

impl<'a> Text<'a> {
    pub fn new(raw: &'a str) -> Text<'a> {
        Text {
            raw,
            lower: OnceCell::new(),
        }
    }

    pub fn raw(&self) -> &'a str {
        self.raw
    }

    pub fn lower(&self) -> &str {
        self.lower.get_or_init(|| self.raw.to_lowercase())
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(source: &str) -> Result<Gate, String> {
        let spec: GateSpec = toml::from_str(source).map_err(|e| e.to_string())?;
        Gate::compile(&spec, 0, &mut Budget::default())
    }

    #[test]
    fn invalid_gates_are_refused_with_herdrs_limits() {
        assert!(gate("").unwrap_err().contains("matcher"));
        assert!(
            gate(r#"not = [ { contains = ["x"] } ]"#).is_err(),
            "a rule needs a positive matcher"
        );
        assert!(
            gate(
                r#"contains = ["a"]
            not = [ {} ]"#
            )
            .unwrap_err()
            .contains("empty not")
        );
        assert!(gate(r#"regex = ['(']"#).unwrap_err().contains("pattern"));
        let long = format!(r#"contains = ["{}"]"#, "x".repeat(MAX_MATCHER_CHARS + 1));
        assert!(gate(&long).unwrap_err().contains("longer"));
        let many = format!(
            "contains = [{}]",
            vec!["\"x\""; MAX_MATCHERS_PER_GATE + 1].join(", ")
        );
        assert!(gate(&many).unwrap_err().contains("matchers"));
        let mut deep = String::from(r#"contains = ["x"]"#);
        for _ in 0..=MAX_DEPTH {
            deep = format!(
                r#"contains = ["x"]
                all = [ {{ {} }} ]"#,
                deep.replace('\n', ", ")
            );
        }
        assert!(gate(&deep).is_err(), "too deep");
    }
}
