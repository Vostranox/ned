// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The settings writer saves only values changed in this session.

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Default,
    /// A key scheme supplies this value only in the absence of an explicit setting.
    Scheme,
    SettingsToml {
        line: u32,
        col: u32,
    },
    Unit {
        file: Arc<str>,
        line: u32,
    },
    /// This session: an interactive change, or Rust code with no file to name.
    Session,
    Project,
    EditorConfig,
    Mode,
}

impl Source {
    pub fn kind(&self) -> &'static str {
        match self {
            Source::Default => "default",
            Source::Scheme => "scheme",
            Source::SettingsToml { .. } => "settings.toml",
            Source::Unit { .. } => "unit",
            Source::Session => "session",
            Source::Project => "project",
            Source::EditorConfig => "editorconfig",
            Source::Mode => "mode",
        }
    }

    pub fn location(&self) -> Option<String> {
        match self {
            Source::SettingsToml { line, col } => Some(format!("settings.toml:{line}:{col}")),
            Source::Unit { file, line } => Some(format!("{file}:{line}")),
            _ => None,
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self, self.location()) {
            (_, Some(location)) => f.write_str(&location),
            (Source::EditorConfig, None) => f.write_str(".editorconfig"),
            (_, None) => f.write_str(self.kind()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provenance {
    pub source: Source,
    pub at: SystemTime,
}

impl Provenance {
    pub fn now(source: Source) -> Self {
        Self {
            source,
            at: SystemTime::now(),
        }
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
