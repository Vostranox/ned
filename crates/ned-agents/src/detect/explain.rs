// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `agent.explain` reports every rule in file order, including those after the winning match.

use std::fmt::Write as _;
use std::sync::Arc;

use ned_core::registry::{RegisterError, Registrar};
use serde_json::{Value as Json, json};

use super::manifest::{Detection, FALLBACK, Manifest};
use super::regions::{Input, Snapshot};
use crate::session::AgentState;

pub const PREVIEW_CHARS: usize = 240;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evaluated {
    pub id: Arc<str>,
    pub priority: i32,
    pub region: String,
    pub state: AgentState,
    pub matched: bool,
    pub region_bytes: usize,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explain {
    pub agent: Arc<str>,
    pub source: &'static str,
    pub version: Option<Arc<str>>,
    pub detection: Detection,
    pub rules: Vec<Evaluated>,
}

pub fn explain(manifest: &Manifest, input: Input<'_>) -> Explain {
    let snapshot = Snapshot::new(input);
    let rules: Vec<Evaluated> = manifest
        .each_rule(&snapshot)
        .map(|(rule, matched, text)| Evaluated {
            id: Arc::clone(&rule.id),
            priority: rule.priority,
            region: rule.region.to_string(),
            state: rule.state,
            matched,
            region_bytes: text.len(),
            preview: preview(text),
        })
        .collect();
    let matched: Vec<bool> = rules.iter().map(|r| r.matched).collect();
    Explain {
        agent: Arc::clone(&manifest.id),
        source: manifest.source.name(),
        version: manifest.version.clone(),
        detection: manifest.decide(&matched),
        rules,
    }
}

fn preview(text: &str) -> String {
    let mut shown: String = text.chars().take(PREVIEW_CHARS).collect();
    if shown.len() < text.len() {
        shown.push_str("...");
    }
    shown
}

impl Explain {
    pub fn fell_back(&self) -> bool {
        !self.rules.iter().any(|r| r.matched)
    }

    pub fn to_json(&self) -> Json {
        let d = &self.detection;
        let rules: Vec<Json> = self
            .rules
            .iter()
            .map(|r| {
                json!({
                    "id": &*r.id,
                    "priority": r.priority,
                    "region": r.region,
                    "state": r.state.name(),
                    "matched": r.matched,
                    "region_bytes": r.region_bytes,
                    "region_preview": r.preview,
                })
            })
            .collect();
        let (matched_rule, fallback_reason) = if self.fell_back() {
            (None, Some(FALLBACK))
        } else {
            (d.reason.as_deref(), None)
        };
        json!({
            "agent": &*self.agent,
            "source": self.source,
            "version": self.version.as_deref(),
            "state": d.state.name(),
            "wait_for": d.wait_for.map(|w| w.name()),
            "matched_rule": matched_rule,
            "fallback_reason": fallback_reason,
            "skip_state_update": d.skip,
            "visible_idle": d.visible_idle,
            "visible_blocker": d.visible_blocker,
            "visible_working": d.visible_working,
            "rules": rules,
        })
    }

    pub fn text(&self) -> String {
        let d = &self.detection;
        let mut out = format!(
            "{} ({} manifest {}): {}",
            self.agent,
            self.source,
            self.version.as_deref().unwrap_or("-"),
            d.state.name()
        );
        if let Some(rule) = d.reason.as_deref().filter(|_| !self.fell_back()) {
            let _ = write!(out, " by rule {rule}");
        } else {
            out.push_str(" (no matching rule)");
        }
        let flags: Vec<&str> = [
            (d.visible_idle, "visible idle"),
            (d.visible_blocker, "visible blocker"),
            (d.visible_working, "visible working"),
            (d.skip, "skips the update"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
        if !flags.is_empty() {
            let _ = write!(out, "; {}", flags.join(", "));
        }
        out.push('\n');
        for r in &self.rules {
            let mark = if r.matched { '*' } else { ' ' };
            let _ = writeln!(
                out,
                "{mark} {:>5} {:<8} {} [{}, {} bytes]",
                r.priority,
                r.state.name(),
                r.id,
                r.region,
                r.region_bytes
            );
        }
        out
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
