// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Performance budgets in `tests/perf/budgets.d/*.toml` match `NED-BENCH <budget> <limit> <value> <unit>`.
//! Limits with the same name can have different bounds on different systems.

use std::collections::BTreeMap;
use std::fs;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::repo::Repo;
use crate::tree;

#[derive(Debug, Deserialize)]
pub struct Budget {
    pub title: String,
    pub gate: String,
    #[serde(rename = "limit")]
    pub limits: Vec<Limit>,
    #[serde(default)]
    pub os: Option<Vec<String>>,
}

impl Budget {
    pub fn applies(&self) -> bool {
        self.measured_on(std::env::consts::OS)
    }

    pub fn limits_here(&self) -> impl Iterator<Item = &Limit> {
        self.limits.iter().filter(|limit| on_this_os(limit.os.as_deref()))
    }
}

fn on_this_os(os: Option<&[String]>) -> bool {
    os.is_none_or(|systems| systems.iter().any(|system| system == std::env::consts::OS))
}

impl Budget {
    pub fn measured_on(&self, os: &str) -> bool {
        self.os
            .as_deref()
            .is_none_or(|systems| systems.iter().any(|system| system == os))
    }
}

#[derive(Debug, Deserialize)]
pub struct Limit {
    pub name: String,
    pub max: Option<f64>,
    pub min: Option<f64>,
    pub unit: String,
    /// Set from the first measurement, then frozen.
    #[serde(default)]
    pub provisional: bool,
    #[serde(default)]
    pub os: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Measurement {
    pub budget: String,
    pub limit: String,
    pub value: f64,
    pub unit: String,
}

#[derive(Debug, Default)]
pub struct Budgets {
    pub by_id: BTreeMap<String, (Budget, String)>,
}

impl Budgets {
    pub fn load(repo: &Repo) -> Result<Budgets> {
        let dir = repo.path("tests/perf/budgets.d");
        let mut budgets = Budgets::default();
        let entries = fs::read_dir(&dir).with_context(|| format!("cannot list {}", dir.display()))?;
        let mut files = entries
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("cannot list {}", dir.display()))?;
        files.sort();
        for file in files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "toml"))
        {
            let name = tree::file_name(file);
            let text = fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?;
            let parsed: BTreeMap<String, Budget> =
                toml::from_str(&text).with_context(|| format!("malformed {}", file.display()))?;
            for (id, budget) in parsed {
                if let Some((_, other)) = budgets.by_id.get(&id) {
                    bail!("{id} is defined in both {other} and {name}");
                }
                budgets.by_id.insert(id, (budget, name.clone()));
            }
        }
        Ok(budgets)
    }

    /// `all` skips unsupported budgets. Naming one explicitly is an error.
    pub fn select(&self, ids: &[String]) -> Result<Vec<String>> {
        if ids.iter().any(|id| id == "all") {
            return Ok(self
                .ids_in_order()
                .into_iter()
                .filter(|id| self.by_id.get(id).is_some_and(|(b, _)| b.applies()))
                .collect());
        }
        for id in ids {
            let Some((budget, _)) = self.by_id.get(id) else {
                bail!(
                    "unknown budget {id} (tests/perf/budgets.d defines {})",
                    self.ids_in_order().join(" ")
                );
            };
            if !budget.applies() {
                bail!(
                    "{id} is measured on {} only",
                    budget
                        .os
                        .as_deref()
                        .map_or_else(|| "?".to_owned(), |systems| systems.join(", "))
                );
            }
        }
        Ok(ids.to_vec())
    }

    pub fn ids_in_order(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.by_id.keys().cloned().collect();
        ids.sort_by_key(|id| id.trim_start_matches('B').parse::<u32>().unwrap_or(u32::MAX));
        ids
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Within,
    Exceeded,
    /// Missing limit, incompatible units or non-finite value.
    Unknown,
}

impl Limit {
    pub fn verdict(&self, measurement: &Measurement) -> Verdict {
        // Normalisation is linear, so the factor of one unit converts the bounds.
        let (Some((dimension, value)), Some((limit_dimension, factor))) = (
            normalize(measurement.value, &measurement.unit),
            normalize(1.0, &self.unit),
        ) else {
            return Verdict::Unknown;
        };
        // A NaN compares false with both bounds and would otherwise pass.
        if dimension != limit_dimension || !value.is_finite() {
            return Verdict::Unknown;
        }
        let too_big = self.max.is_some_and(|max| value > max * factor);
        let too_small = self.min.is_some_and(|min| value < min * factor);
        if too_big || too_small {
            Verdict::Exceeded
        } else {
            Verdict::Within
        }
    }

    pub fn describe(&self) -> String {
        let bound = match (self.max, self.min) {
            (Some(max), _) => format!("<= {max} {}", self.unit),
            (None, Some(min)) => format!(">= {min} {}", self.unit),
            (None, None) => "reported".to_owned(),
        };
        if self.provisional {
            format!("{bound} (provisional)")
        } else {
            bound
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Dimension {
    Time,
    Bytes,
    Rate,
    Other(String),
}

/// Convert byte rates only. Other rates such as `events/s` must match exactly.
fn normalize(value: f64, unit: &str) -> Option<(Dimension, f64)> {
    if let Some(factor) = unit.strip_suffix("/s").and_then(bytes) {
        return Some((Dimension::Rate, value * factor));
    }
    if let Some(factor) = bytes(unit) {
        return Some((Dimension::Bytes, value * factor));
    }
    let time = match unit {
        "ns" => 1.0,
        "us" | "µs" => 1e3,
        "ms" => 1e6,
        "s" => 1e9,
        "" => return None,
        other => return Some((Dimension::Other(other.to_owned()), value)),
    };
    Some((Dimension::Time, value * time))
}

fn bytes(unit: &str) -> Option<f64> {
    Some(match unit {
        "B" => 1.0,
        "KB" => 1e3,
        "KiB" => 1024.0,
        "MB" => 1e6,
        "MiB" => 1024.0 * 1024.0,
        "GB" => 1e9,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    })
}

/// A report can share a line with libtest's `test <name> ... ` prefix.
pub fn measurements(output: &str) -> Vec<Measurement> {
    output
        .lines()
        .filter_map(|line| {
            let (_, report) = line.split_once("NED-BENCH ")?;
            let mut fields = report.split_whitespace();
            let (budget, limit, value, unit) =
                (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
            Some(Measurement {
                budget: budget.to_owned(),
                limit: limit.to_owned(),
                value: value.parse().ok()?,
                unit: unit.to_owned(),
            })
        })
        .collect()
}
