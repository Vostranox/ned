// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Agent detection rules. The highest priority wins, with ties in file order.
//! herdr's manifests ship in `runtime/agents/manifests/` (Apache-2.0,
//! `docs/legal/THIRD_PARTY.d/agent-detection.md`).

use std::sync::{Arc, OnceLock};

use ned_core::registry::{RegisterError, Registrar};
use serde::Deserialize;

use super::gates::{Budget, Gate, GateSpec, Text};
use super::regions::{Input, Region, Snapshot, TOP_LINES_ENGINE};
use super::reply::{ReplyCut, ReplySpec};
use crate::session::{AgentState, WaitFor};

pub const ENGINE: u32 = 3;

pub const MAX_RULES: usize = 128;

pub const FALLBACK: &str = "no_matching_rule";

const BUNDLED: [(&str, &str); 22] = [
    (
        "amp",
        include_str!("../../../../runtime/agents/manifests/amp.toml"),
    ),
    (
        "antigravity",
        include_str!("../../../../runtime/agents/manifests/antigravity.toml"),
    ),
    (
        "claude",
        include_str!("../../../../runtime/agents/manifests/claude.toml"),
    ),
    (
        "cline",
        include_str!("../../../../runtime/agents/manifests/cline.toml"),
    ),
    (
        "codex",
        include_str!("../../../../runtime/agents/manifests/codex.toml"),
    ),
    (
        "cursor",
        include_str!("../../../../runtime/agents/manifests/cursor.toml"),
    ),
    (
        "devin",
        include_str!("../../../../runtime/agents/manifests/devin.toml"),
    ),
    (
        "droid",
        include_str!("../../../../runtime/agents/manifests/droid.toml"),
    ),
    (
        "gemini",
        include_str!("../../../../runtime/agents/manifests/gemini.toml"),
    ),
    (
        "github-copilot",
        include_str!("../../../../runtime/agents/manifests/github-copilot.toml"),
    ),
    (
        "grok",
        include_str!("../../../../runtime/agents/manifests/grok.toml"),
    ),
    (
        "hermes",
        include_str!("../../../../runtime/agents/manifests/hermes.toml"),
    ),
    (
        "kilo",
        include_str!("../../../../runtime/agents/manifests/kilo.toml"),
    ),
    (
        "kimi",
        include_str!("../../../../runtime/agents/manifests/kimi.toml"),
    ),
    (
        "kiro",
        include_str!("../../../../runtime/agents/manifests/kiro.toml"),
    ),
    (
        "letta",
        include_str!("../../../../runtime/agents/manifests/letta.toml"),
    ),
    (
        "maki",
        include_str!("../../../../runtime/agents/manifests/maki.toml"),
    ),
    (
        "muse",
        include_str!("../../../../runtime/agents/manifests/muse.toml"),
    ),
    (
        "opencode",
        include_str!("../../../../runtime/agents/manifests/opencode.toml"),
    ),
    ("pi", include_str!("../../../../runtime/agents/manifests/pi.toml")),
    (
        "qodercli",
        include_str!("../../../../runtime/agents/manifests/qodercli.toml"),
    ),
    (
        "qwen",
        include_str!("../../../../runtime/agents/manifests/qwen.toml"),
    ),
];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StateSpec {
    Idle,
    Working,
    Error,
    Done,
    Blocked,
    Unknown,
}

impl From<StateSpec> for AgentState {
    fn from(state: StateSpec) -> AgentState {
        match state {
            StateSpec::Idle => AgentState::Idle,
            StateSpec::Error => AgentState::Error,
            StateSpec::Done => AgentState::Done,
            StateSpec::Working => AgentState::Working,
            StateSpec::Blocked => AgentState::Blocked,
            StateSpec::Unknown => AgentState::Unknown,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestSpec {
    id: String,
    version: Option<String>,
    min_engine_version: Option<u32>,
    #[serde(rename = "updated_at")]
    _updated_at: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    reply: Option<ReplySpec>,
    #[serde(default)]
    rules: Vec<RuleSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    id: String,
    state: Option<StateSpec>,
    wait_for: Option<WaitFor>,
    #[serde(default)]
    priority: i32,
    #[serde(default = "whole_recent")]
    region: String,
    #[serde(default)]
    visible_idle: bool,
    #[serde(default)]
    visible_blocker: bool,
    #[serde(default)]
    visible_working: bool,
    #[serde(default)]
    skip_state_update: bool,
    #[serde(default)]
    all: Vec<GateSpec>,
    #[serde(default)]
    any: Vec<GateSpec>,
    #[serde(default, rename = "not")]
    not: Vec<GateSpec>,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    regex: Vec<String>,
    #[serde(default)]
    line_regex: Vec<String>,
}

fn whole_recent() -> String {
    "whole_recent".to_owned()
}

impl RuleSpec {
    fn gate(&self) -> GateSpec {
        GateSpec {
            all: self.all.clone(),
            any: self.any.clone(),
            not: self.not.clone(),
            contains: self.contains.clone(),
            regex: self.regex.clone(),
            line_regex: self.line_regex.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Bundled,
    User,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Bundled => "bundled",
            Source::User => "user",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub id: Arc<str>,
    pub state: AgentState,
    pub wait_for: Option<WaitFor>,
    pub priority: i32,
    pub region: Region,
    pub visible_idle: bool,
    pub visible_blocker: bool,
    pub visible_working: bool,
    /// Preserve the last state.
    /// A transcript viewer or model picker reveals nothing about the turn.
    pub skip: bool,
    gate: Gate,
}

impl Rule {
    pub fn matches(&self, text: &Text<'_>) -> bool {
        self.gate.matches(text)
    }
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub id: Arc<str>,
    pub version: Option<Arc<str>>,
    pub min_engine: Option<u32>,
    pub aliases: Vec<Arc<str>>,
    pub rules: Vec<Rule>,
    pub reply: Option<ReplyCut>,
    pub source: Source,
    /// Indexes into `rules` in evaluation order.
    order: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detection {
    pub state: AgentState,
    pub wait_for: Option<WaitFor>,
    pub visible_idle: bool,
    pub visible_blocker: bool,
    pub visible_working: bool,
    pub skip: bool,
    pub reason: Option<Arc<str>>,
}

impl Detection {
    fn of(rule: &Rule) -> Detection {
        Detection {
            state: rule.state,
            wait_for: rule.wait_for,
            visible_idle: rule.visible_idle && rule.state == AgentState::Idle,
            visible_blocker: rule.visible_blocker && rule.state == AgentState::Blocked,
            visible_working: rule.visible_working && rule.state == AgentState::Working,
            skip: rule.skip,
            reason: Some(Arc::clone(&rule.id)),
        }
    }

    fn fallback() -> Detection {
        Detection {
            state: AgentState::Unknown,
            reason: Some(Arc::from(FALLBACK)),
            ..Detection::default()
        }
    }
}

impl Manifest {
    pub fn parse(source: &str, from: Source) -> Result<Manifest, String> {
        let spec: ManifestSpec = toml::from_str(source).map_err(|err| err.to_string())?;
        compile(spec, from)
    }

    pub fn names(&self, name: &str) -> bool {
        &*self.id == name || self.aliases.iter().any(|a| &**a == name)
    }

    pub fn evaluate(&self, input: Input<'_>) -> Detection {
        self.evaluate_screen(input, false).0
    }

    /// A working title can outlast the turn. For submission only, look past it
    /// to the next winning rule, including a live prompt or a transcript viewer.
    pub(super) fn evaluate_screen(&self, input: Input<'_>, check_submission: bool) -> (Detection, bool) {
        let snapshot = Snapshot::new(input);
        let mut texts = Texts::default();
        let mut matches = self
            .order
            .iter()
            .map(|&at| &self.rules[at])
            .filter(|r| r.matches(texts.of(r.region, &snapshot)));
        let Some(first) = matches.next() else {
            return (Detection::fallback(), false);
        };
        let blocked = check_submission
            && std::iter::once(first)
                .chain(matches)
                .find(|r| r.skip || r.region != Region::OscTitle || r.state != AgentState::Working)
                .is_some_and(|r| {
                    !r.skip
                        && r.state == AgentState::Blocked
                        && (r.visible_blocker || r.wait_for == Some(WaitFor::Permission))
                });
        (Detection::of(first), blocked)
    }

    pub(crate) fn each_rule<'a>(
        &'a self,
        snapshot: &Snapshot<'a>,
    ) -> impl Iterator<Item = (&'a Rule, bool, &'a str)> + 'a {
        let mut texts = Texts::default();
        let snapshot = snapshot.clone();
        self.rules.iter().map(move |rule| {
            let text = texts.of(rule.region, &snapshot);
            (rule, rule.matches(text), text.raw())
        })
    }

    /// `matched` must be in file order.
    pub(crate) fn decide(&self, matched: &[bool]) -> Detection {
        self.order
            .iter()
            .find(|&&at| matched.get(at).copied().unwrap_or(false))
            .map_or_else(Detection::fallback, |&at| Detection::of(&self.rules[at]))
    }
}

#[derive(Default)]
struct Texts<'a> {
    read: Vec<(Region, Text<'a>)>,
}

impl<'a> Texts<'a> {
    fn of(&mut self, region: Region, snapshot: &Snapshot<'a>) -> &Text<'a> {
        let at = match self.read.iter().position(|(r, _)| *r == region) {
            Some(at) => at,
            None => {
                self.read.push((region, Text::new(region.extract(snapshot))));
                self.read.len() - 1
            }
        };
        &self.read[at].1
    }
}

fn compile(spec: ManifestSpec, from: Source) -> Result<Manifest, String> {
    if spec.id.trim().is_empty() {
        return Err("the manifest has no id".to_owned());
    }
    if let Some(engine) = spec.min_engine_version.filter(|e| *e > ENGINE) {
        return Err(format!("it needs engine {engine}; this is engine {ENGINE}"));
    }
    if let Some(version) = spec.version.as_deref().filter(|v| !dotted(v)) {
        return Err(format!("version {version:?} is not dotted numbers"));
    }
    if spec.rules.is_empty() {
        return Err("a manifest needs at least one rule".to_owned());
    }
    if spec.rules.len() > MAX_RULES {
        return Err(format!("{} rules (at most {MAX_RULES})", spec.rules.len()));
    }
    let mut budget = Budget::default();
    let rules = spec
        .rules
        .iter()
        .map(|rule| {
            compile_rule(rule, spec.min_engine_version, &mut budget)
                .map_err(|err| format!("rule {}: {err}", rule.id))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let reply = spec
        .reply
        .map(|reply| ReplyCut::compile(reply, &mut budget).map_err(|err| format!("reply: {err}")))
        .transpose()?;
    let mut order: Vec<usize> = (0..rules.len()).collect();
    order.sort_by_key(|&at| std::cmp::Reverse(rules[at].priority));
    Ok(Manifest {
        id: Arc::from(spec.id.as_str()),
        version: spec.version.as_deref().map(Arc::from),
        min_engine: spec.min_engine_version,
        aliases: spec.aliases.iter().map(|a| Arc::from(a.as_str())).collect(),
        rules,
        reply,
        source: from,
        order,
    })
}

fn compile_rule(rule: &RuleSpec, engine: Option<u32>, budget: &mut Budget) -> Result<Rule, String> {
    if rule.id.trim().is_empty() {
        return Err("a rule without an id".to_owned());
    }
    let state = rule.state.map_or(AgentState::Unknown, AgentState::from);
    let evidence = rule.visible_idle || rule.visible_blocker || rule.visible_working;
    if rule.skip_state_update && (state != AgentState::Unknown || evidence) {
        return Err("skip_state_update needs state \"unknown\" and no evidence flags".to_owned());
    }
    if rule.wait_for.is_some() && state != AgentState::Blocked {
        return Err("wait_for requires a blocked rule".to_owned());
    }
    let region = Region::parse(&rule.region).map_err(|spec| format!("no region {spec:?}"))?;
    if matches!(region, Region::TopNonEmptyLines(_)) && engine.is_some_and(|e| e < TOP_LINES_ENGINE) {
        return Err(format!(
            "top_non_empty_lines needs min_engine_version {TOP_LINES_ENGINE}"
        ));
    }
    Ok(Rule {
        id: Arc::from(rule.id.as_str()),
        state,
        wait_for: (state == AgentState::Blocked).then(|| rule.wait_for.unwrap_or(WaitFor::Input)),
        priority: rule.priority,
        region,
        visible_idle: rule.visible_idle,
        visible_blocker: rule.visible_blocker,
        visible_working: rule.visible_working,
        skip: rule.skip_state_update,
        gate: Gate::compile(&rule.gate(), 0, budget)?,
    })
}

fn dotted(version: &str) -> bool {
    version
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// Call it off the core. First use compiles the manifest's patterns.
pub fn bundled(name: &str) -> Option<Arc<Manifest>> {
    static PARSED: [OnceLock<Option<Arc<Manifest>>>; BUNDLED.len()] =
        [const { OnceLock::new() }; BUNDLED.len()];
    let agent = super::identify::agent(name)?;
    let at = BUNDLED.iter().position(|(file, _)| *file == agent.manifest)?;
    PARSED[at]
        .get_or_init(|| match Manifest::parse(BUNDLED[at].1, Source::Bundled) {
            Ok(manifest) => Some(Arc::new(manifest)),
            Err(err) => {
                tracing::error!(target: "ned_agents", "the bundled {} manifest: {err}", agent.label);
                None
            }
        })
        .clone()
}

pub fn bundled_files() -> impl Iterator<Item = &'static str> {
    BUNDLED.iter().map(|(file, _)| *file)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::identify::AGENTS;
    use super::*;

    #[test]
    fn submission_uses_the_current_dialog_even_with_a_working_title() {
        let blocks = |kind, title, screen| {
            let input = Input {
                title,
                screen,
                progress: "",
            };
            let manifest = bundled(kind).unwrap();
            let (detection, blocked) = manifest.evaluate_screen(input, true);
            assert_eq!(detection, manifest.evaluate(input));
            blocked
        };
        assert!(blocks(
            "kimi",
            "",
            "Requesting approval\nApprove once\nReject\n↵ confirm"
        ));
        let dialog = "Bash command\nDo you want to proceed?\n❯ 1. Yes";
        let prompt = format!("{dialog}\n────\n❯ explain\n────");
        for title in ["✳ Claude Code", "⠋ Claude Code"] {
            assert!(blocks("claude", title, dialog));
            assert!(!blocks("claude", title, &prompt));
        }
        assert!(!blocks(
            "claude",
            "",
            "Run a dynamic workflow?\nEsc to cancel\nShowing detailed transcript · ctrl+o to toggle"
        ));
    }

    #[test]
    fn every_bundled_manifest_compiles_and_names_its_agent() {
        for agent in AGENTS {
            let manifest = bundled(agent.label).unwrap_or_else(|| panic!("{}", agent.label));
            assert_eq!(&*manifest.id, agent.label, "{}", agent.manifest);
            for alias in &manifest.aliases {
                assert!(
                    agent.aliases.contains(&&**alias) || alias.starts_with("herdr:"),
                    "{}: alias {alias}",
                    agent.label
                );
            }
            assert_eq!(manifest.source, Source::Bundled);
        }
        assert_eq!(bundled_files().count(), AGENTS.len());
        assert!(bundled("nano").is_none());
    }

    #[test]
    fn priorities_order_the_rules_with_ties_in_file_order() {
        let manifest = Manifest::parse(
            r#"
            id = "t"
            [[rules]]
            id = "low"
            state = "idle"
            priority = 1
            contains = ["x"]
            [[rules]]
            id = "high-first"
            state = "working"
            priority = 5
            contains = ["x"]
            [[rules]]
            id = "high-second"
            state = "blocked"
            priority = 5
            contains = ["x"]
            "#,
            Source::User,
        )
        .unwrap();
        let input = Input {
            screen: "x",
            ..Input::default()
        };
        let detection = manifest.evaluate(input);
        assert_eq!(detection.reason.as_deref(), Some("high-first"));
        assert_eq!(detection.state, AgentState::Working);
        assert!(!detection.visible_working, "no evidence flag on the rule");
        let none = manifest.evaluate(Input {
            screen: "y",
            ..Input::default()
        });
        assert_eq!(
            (none.state, none.reason.as_deref()),
            (AgentState::Unknown, Some(FALLBACK))
        );
    }

    #[test]
    fn manifests_herdr_refuses_are_refused() {
        let base = "id = \"t\"\n";
        let refuse = |body: &str| Manifest::parse(&format!("{base}{body}"), Source::User).unwrap_err();
        assert!(refuse("").contains("at least one rule"));
        assert!(refuse("bogus = 1\n[[rules]]\nid='r'\ncontains=['x']").contains("unknown field"));
        assert!(refuse("min_engine_version = 4\n[[rules]]\nid='r'\ncontains=['x']").contains("engine 4"));
        assert!(refuse("version = '1.x'\n[[rules]]\nid='r'\ncontains=['x']").contains("dotted"));
        assert!(
            refuse("[[rules]]\nid='r'\nstate='idle'\nskip_state_update=true\ncontains=['x']")
                .contains("skip_state_update")
        );
        assert!(refuse("[[rules]]\nid='r'\nregion='middle'\ncontains=['x']").contains("no region"));
        assert!(
            refuse(
                "min_engine_version = 2\n[[rules]]\nid='r'\nregion='top_non_empty_lines(3)'\ncontains=['x']"
            )
            .contains("top_non_empty_lines")
        );
        assert!(refuse("[[rules]]\nid=''\ncontains=['x']").contains("without an id"));
        let many: String = (0..=MAX_RULES)
            .map(|i| format!("[[rules]]\nid='r{i}'\ncontains=['x']\n"))
            .collect();
        assert!(refuse(&many).contains("at most"));
    }
}
