// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The narrowing keys shared by the buffer switcher and its documentation.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::buffer::kind::Group;
use crate::option::{OptType, opt};
use crate::{CmdError, Cx, Editor, Value};

#[derive(Clone, Copy)]
pub enum Narrow {
    Group(Group),
    Hidden,
    Modified,
    /// Buffers, recent files and roots belonging to projects.
    Project,
    /// Recent files without a buffer.
    RecentFiles,
    Bookmarks,
}

use Narrow::{Bookmarks, Hidden, Modified, Project, RecentFiles};

const CHOICES: [Narrow; 10] = [
    Narrow::Group(Group::Files),
    Narrow::Group(Group::Terminals),
    Narrow::Group(Group::Agents),
    Narrow::Group(Group::Git),
    Narrow::Group(Group::Other),
    Hidden,
    Modified,
    Project,
    RecentFiles,
    Bookmarks,
];

impl Narrow {
    fn field(self) -> &'static str {
        match self {
            Self::Group(g) => g.name(),
            Hidden => "hidden",
            Modified => "modified",
            Project => "project",
            RecentFiles => "recent_files",
            Bookmarks => "bookmarks",
        }
    }

    fn default_key(self) -> char {
        match self {
            Self::Group(Group::Files) => 'b',
            Self::Group(Group::Terminals) => 't',
            Self::Group(Group::Agents) => 'a',
            Self::Group(Group::Git) => 'g',
            Self::Group(Group::Other) => 'o',
            Hidden => ' ',
            Modified => '*',
            Project => 'p',
            RecentFiles => 'f',
            Bookmarks => 'm',
        }
    }
}

type Settings = BTreeMap<Arc<str>, Arc<str>>;

crate::declare_options! {
    /// A single printable character per buffer-switcher source. Omitted fields keep their default
    /// keys. Each key must be distinct, including the sources added by the universal prefix.
    pub NARROW_KEYS: Settings = "buffers.narrow_keys",
        default CHOICES.map(|c| (c.field().into(), c.default_key().to_string().into())).into(),
        scopes GLOBAL, flags PERSIST,
        type OptType::Record(CHOICES.map(|c| (c.field().into(), OptType::Str)).into()),
        example BTreeMap::from([(Arc::from("agents"), Arc::from("x"))]), apply validate;
}

/// The effective keys, including the defaults of omitted fields.
pub struct Keys(Settings);

impl Keys {
    pub fn of(ed: &Editor) -> Self {
        Self(opt(ed, NARROW_KEYS, Default::default(), Default::default()))
    }

    pub fn key(&self, source: Narrow) -> char {
        self.0
            .get(source.field())
            .and_then(|s| s.chars().next())
            .unwrap_or_else(|| source.default_key())
    }

    pub fn describe(&self) -> String {
        describe_keys(CHOICES.map(|source| (self.key(source), source.field())))
    }
}

pub fn describe_keys<N: AsRef<str>>(sources: impl IntoIterator<Item = (char, N)>) -> String {
    sources
        .into_iter()
        .map(|(key, name)| match key {
            ' ' => format!("Space {}", name.as_ref()),
            _ => format!("{key} {}", name.as_ref()),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn validate(_: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Map(settings)) = args.first() else {
        return Ok(Value::Nil);
    };
    let mut used = BTreeMap::new();
    for source in CHOICES {
        let name = source.field();
        let key = match settings.get(name).and_then(Value::as_str) {
            None => source.default_key(),
            Some(text) => {
                let mut chars = text.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if !c.is_control() && (!c.is_whitespace() || c == ' ') => c,
                    _ => return Err(CmdError::user(format!("{name} needs one printable character"))),
                }
            }
        };
        if let Some(other) = used.insert(key, name) {
            return Err(CmdError::user(format!("{other} and {name} both use {key:?}")));
        }
    }
    Ok(Value::Nil)
}
