// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check `ned-plugin.toml` before running package code. Reject unknown fields so a misspelled
//! trigger cannot silently leave a package unloaded.

use semver::{Version, VersionReq};
use serde::Deserialize;
use toml::Spanned;

pub const FILE: &str = "ned-plugin.toml";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    /// Semver requirement on `ned.api_version`. Omit to accept any API.
    #[serde(default)]
    pub ned: Option<String>,
    /// Defaults to the package name without the `ned-` prefix.
    #[serde(default)]
    pub main: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// A local package with no triggers loads immediately.
    #[serde(default)]
    pub lazy: Lazy,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lazy {
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub modes: Vec<Spanned<String>>,
    /// The line of each of `modes`.
    #[serde(skip)]
    pub mode_lines: Vec<usize>,
    #[serde(default)]
    pub events: Vec<String>,
    /// Global keys that the package binds itself.
    #[serde(default)]
    pub keys: Vec<String>,
}

impl Lazy {
    pub fn any(&self) -> bool {
        !(self.commands.is_empty() && self.modes.is_empty() && self.events.is_empty() && self.keys.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("{FILE}: {0}")]
    Invalid(String),
    #[error("{FILE}: `ned = \"{range}\"` is no version range: {reason}")]
    Range { range: String, reason: String },
    #[error("{name} needs the ned API {range}, and this ned has API {api}")]
    Excluded {
        name: String,
        range: String,
        api: String,
    },
}

pub fn parse(text: &str) -> Result<Manifest, ManifestError> {
    let line_after = |before: &str| before.matches('\n').count() + 1;
    let mut manifest: Manifest = toml::from_str(text).map_err(|err| {
        let message = err.message();
        let Some(before) = err.span().and_then(|span| text.get(..span.start)) else {
            return ManifestError::Invalid(message.to_owned());
        };
        let line = line_after(before);
        let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
        ManifestError::Invalid(format!("line {line}, column {column}: {message}"))
    })?;
    let lazy = &mut manifest.lazy;
    let starts = lazy.modes.iter().map(|mode| mode.span().start);
    lazy.mode_lines = starts
        .map(|at| line_after(text.get(..at).unwrap_or_default()))
        .collect();
    Ok(manifest)
}

/// `ned.api_version` may omit trailing components, so `1.0` means `1.0.0`.
pub fn version(version: &str) -> Option<Version> {
    let mut parts = version.trim().splitn(3, '.');
    let mut part = || parts.next().map_or(Some(0), |p| p.parse::<u64>().ok());
    Some(Version::new(part()?, part()?, part()?))
}

impl Manifest {
    pub fn admit(&self, api: &str) -> Result<(), ManifestError> {
        let Some(range) = self.ned.as_deref() else {
            return Ok(());
        };
        let req = VersionReq::parse(range).map_err(|err| ManifestError::Range {
            range: range.to_owned(),
            reason: err.to_string(),
        })?;
        let running = version(api).unwrap_or_else(|| Version::new(0, 0, 0));
        if req.matches(&running) {
            Ok(())
        } else {
            Err(ManifestError::Excluded {
                name: self.name.clone(),
                range: range.to_owned(),
                api: api.to_owned(),
            })
        }
    }
}
