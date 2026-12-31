// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Subscriptions name modes and options so they survive reloads and can precede definitions.

use std::fmt;
use std::sync::Arc;

use ned_base::{ErrorKind, Kinded, ModeId, OptionId};

use super::bus::Runner;
use crate::registry::{RegisterError, Registrar, Registry};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EventKind {
    BufferCreated,
    /// `buffer.renamed` with the old and new names.
    BufferRenamed,
    /// `buffer.changed`: the batch's change sets with their origins.
    BufferChanged,
    BufferPreSave,
    BufferSaved,
    BufferKillQuery,
    BufferKilled,
    /// Carries the new major mode name first, then the previous one.
    BufferModeChanged,
    /// Names the outgoing major mode at the start of activation.
    ModeLeaving,
    ModeEnabled(Option<ModeId>),
    ModeDisabled(Option<ModeId>),
    CommandPre,
    CommandPost,
    ViewBufferChanged,
    /// `space.changed`: the set of spaces, their names or their buffer memberships changed.
    SpaceChanged,
    ViewSelectionChanged,
    /// `view.visible_range` (coalesced; viewport-lazy providers answer it).
    ViewVisibleRange,
    /// Carries the frame whose windows or cell metrics changed.
    LayoutChanged,
    FocusChanged,
    Idle,
    OptionChanged(OptionId),
    /// Only subscriptions use this wildcard. Emitted events identify the option.
    AnyOptionChanged,
    KeysSchemeChanged,
    ConfigReloaded,
    StartupDone,
    StartupIdle,
    ExitQuery,
    Exit,
    Feature(Arc<str>),
    Custom(Arc<str>),
}

const FIXED: [(&str, EventKind); 27] = [
    ("buffer.created", EventKind::BufferCreated),
    ("buffer.renamed", EventKind::BufferRenamed),
    ("buffer.changed", EventKind::BufferChanged),
    ("buffer.pre_save", EventKind::BufferPreSave),
    ("buffer.saved", EventKind::BufferSaved),
    ("buffer.kill_query", EventKind::BufferKillQuery),
    ("buffer.killed", EventKind::BufferKilled),
    ("buffer.mode_changed", EventKind::BufferModeChanged),
    ("mode.leaving", EventKind::ModeLeaving),
    ("mode.enabled", EventKind::ModeEnabled(None)),
    ("mode.disabled", EventKind::ModeDisabled(None)),
    ("command.pre", EventKind::CommandPre),
    ("command.post", EventKind::CommandPost),
    ("view.buffer_changed", EventKind::ViewBufferChanged),
    ("space.changed", EventKind::SpaceChanged),
    ("view.selection_changed", EventKind::ViewSelectionChanged),
    ("view.visible_range", EventKind::ViewVisibleRange),
    ("layout.changed", EventKind::LayoutChanged),
    ("focus.changed", EventKind::FocusChanged),
    ("idle", EventKind::Idle),
    ("option.changed", EventKind::AnyOptionChanged),
    ("keys.scheme_changed", EventKind::KeysSchemeChanged),
    ("config.reloaded", EventKind::ConfigReloaded),
    ("startup.done", EventKind::StartupDone),
    ("startup.idle", EventKind::StartupIdle),
    ("exit.query", EventKind::ExitQuery),
    ("exit", EventKind::Exit),
];

/// The namespaces of the features' own events: Rust features fire them, `ned.emit` never does.
const FEATURE_PREFIXES: [&str; 16] = [
    "job.",
    "compile.",
    "file.",
    "git.",
    "terminal.",
    "lsp.",
    "diagnostics.",
    "agent.",
    "review.",
    "checkpoint.",
    "session.",
    "pkg.",
    "project.",
    "edit_session.",
    "dir.",
    "isearch.",
];

const EDITOR_PREFIXES: [&str; 11] = [
    "buffer.", "mode.", "command.", "view.", "layout.", "focus.", "option.", "keymap.", "config.",
    "startup.", "exit.",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventName {
    /// The kind: `ModeEnabled(None)`, `ModeDisabled(None)` or `AnyOptionChanged` for a named mode or option.
    pub kind: EventKind,
    pub about: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EventNameError {
    #[error("unknown event `{0}` (the editor's events: {known})", known = known_events())]
    Unknown(Arc<str>),
    #[error("`{0}` is not a custom event (custom events are named `<package>.<name>`)")]
    NotCustom(Arc<str>),
}

impl Kinded for EventNameError {
    fn kind(&self) -> ErrorKind {
        match self {
            EventNameError::Unknown(_) => ErrorKind::NotFound,
            EventNameError::NotCustom(_) => ErrorKind::InvalidArgument,
        }
    }
}

impl EventKind {
    pub fn parse(name: &str) -> Result<EventName, EventNameError> {
        let plain = |kind| EventName { kind, about: None };
        let name = alias(name);
        if let Some((_, kind)) = FIXED.iter().find(|(fixed, _)| *fixed == name) {
            return Ok(plain(kind.clone()));
        }
        let named = [
            ("mode.enabled:", EventKind::ModeEnabled(None)),
            ("mode:", EventKind::ModeEnabled(None)),
            ("mode.disabled:", EventKind::ModeDisabled(None)),
            ("option.changed:", EventKind::AnyOptionChanged),
        ];
        for (prefix, kind) in named {
            if let Some(about) = name.strip_prefix(prefix).filter(|about| !about.is_empty()) {
                return Ok(EventName {
                    kind,
                    about: Some(Arc::from(about)),
                });
            }
        }
        if !is_dotted(name) || EDITOR_PREFIXES.iter().any(|p| name.starts_with(p)) {
            return Err(EventNameError::Unknown(Arc::from(name)));
        }
        let kind = if FEATURE_PREFIXES.iter().any(|p| name.starts_with(p)) {
            EventKind::Feature(Arc::from(name))
        } else {
            EventKind::Custom(Arc::from(name))
        };
        Ok(plain(kind))
    }

    pub fn custom(name: &str) -> Result<EventKind, EventNameError> {
        let reserved = FIXED.iter().any(|(fixed, _)| *fixed == alias(name))
            || EDITOR_PREFIXES
                .iter()
                .chain(&FEATURE_PREFIXES)
                .any(|p| name.starts_with(p));
        if reserved {
            return Err(EventNameError::NotCustom(Arc::from(name)));
        }
        if !is_dotted(name) {
            return Err(EventNameError::Unknown(Arc::from(name)));
        }
        Ok(EventKind::Custom(Arc::from(name)))
    }

    pub fn name(&self, reg: &Registry) -> String {
        match self {
            EventKind::ModeEnabled(Some(m)) => format!("mode.enabled:{}", mode_name(reg, *m)),
            EventKind::ModeDisabled(Some(m)) => format!("mode.disabled:{}", mode_name(reg, *m)),
            EventKind::OptionChanged(o) => {
                format!("option.changed:{}", reg.options.get(*o).map_or("?", |d| &*d.name))
            }
            EventKind::Feature(name) | EventKind::Custom(name) => name.to_string(),
            fixed => fixed_name(fixed).to_owned(),
        }
    }

    /// Vetoes must be queried and never delivered as notifications.
    pub fn runner(&self) -> Runner {
        match self {
            EventKind::BufferKillQuery | EventKind::ExitQuery => Runner::AskAll,
            _ => Runner::Emit,
        }
    }

    pub fn mirrored(&self) -> Option<&str> {
        match self {
            EventKind::Feature(name) | EventKind::Custom(name) => Some(name),
            _ => None,
        }
    }

    /// Unqualified mode and option subscriptions match any subject.
    pub fn reaches(&self, want: &EventKind) -> bool {
        match (want, self) {
            (EventKind::ModeEnabled(None), EventKind::ModeEnabled(_))
            | (EventKind::ModeDisabled(None), EventKind::ModeDisabled(_))
            | (EventKind::AnyOptionChanged, EventKind::OptionChanged(_)) => true,
            (want, kind) => want == kind,
        }
    }

    pub fn about<'r>(&self, reg: &'r Registry) -> Option<&'r str> {
        match self {
            EventKind::ModeEnabled(Some(m)) | EventKind::ModeDisabled(Some(m)) => {
                reg.modes.get(*m).map(|d| &*d.name)
            }
            EventKind::OptionChanged(o) => reg.options.get(*o).map(|d| &*d.name),
            _ => None,
        }
    }

    pub fn mode(&self) -> Option<ModeId> {
        match self {
            EventKind::ModeEnabled(m) | EventKind::ModeDisabled(m) => *m,
            _ => None,
        }
    }

    /// View events coalesce by buffer if the emitter omits the view.
    pub(crate) fn coalesces(&self) -> bool {
        matches!(
            self,
            EventKind::ViewSelectionChanged | EventKind::ViewVisibleRange | EventKind::SpaceChanged
        )
    }
}

pub fn catalogue() -> impl Iterator<Item = &'static str> {
    FIXED.iter().map(|(name, _)| *name).chain([
        "mode.enabled:<mode>",
        "mode.disabled:<mode>",
        "option.changed:<option>",
    ])
}

fn known_events() -> String {
    let known: Vec<&str> = catalogue().collect();
    format!(
        "{}; features' `job.*`, `compile.*` …; custom `<package>.<name>`",
        known.join(", ")
    )
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.kind, &self.about) {
            (EventKind::ModeEnabled(_), Some(mode)) => write!(f, "mode.enabled:{mode}"),
            (EventKind::ModeDisabled(_), Some(mode)) => write!(f, "mode.disabled:{mode}"),
            (EventKind::AnyOptionChanged, Some(option)) => write!(f, "option.changed:{option}"),
            (EventKind::Feature(name) | EventKind::Custom(name), _) => f.write_str(name),
            (kind, _) => f.write_str(fixed_name(kind)),
        }
    }
}

fn fixed_name(kind: &EventKind) -> &'static str {
    FIXED
        .iter()
        .find(|(_, fixed)| fixed == kind)
        .map_or("?", |(name, _)| name)
}

/// `mode:<m>` is handled with the named events.
fn alias(name: &str) -> &str {
    match name {
        "before_save" => "buffer.pre_save",
        "after_save" => "buffer.saved",
        _ => name,
    }
}

fn is_dotted(name: &str) -> bool {
    let well_formed = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    };
    name.contains('.') && name.split('.').all(well_formed)
}

fn mode_name(reg: &Registry, m: ModeId) -> &str {
    reg.modes.get(m).map_or("?", |d| &d.name)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_custom_names_can_be_emitted() {
        assert_eq!(
            EventKind::custom("mypkg.ready"),
            Ok(EventKind::Custom(Arc::from("mypkg.ready")))
        );
        for reserved in [
            "buffer.changed",
            "job.exited",
            "mode.enabled",
            "startup.done",
            "pkg.changed",
            "edit_session.ended",
            "exit",
        ] {
            assert!(
                matches!(EventKind::custom(reserved), Err(EventNameError::NotCustom(_))),
                "{reserved}"
            );
        }
        assert!(matches!(
            EventKind::custom("nodot"),
            Err(EventNameError::Unknown(_))
        ));
    }
}
