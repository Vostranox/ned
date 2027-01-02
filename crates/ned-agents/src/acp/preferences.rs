// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Only model and effort can carry over to a different conversation with the same agent.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ned_acp::sessions::Open;
use ned_base::SessionId;
use ned_core::Cx;
use ned_core::option::OptValue;
use ned_core::session::recipe::{value_from_json, value_to_json};
use ned_git::checkpoint::CheckpointRef;
use ned_store::{DocSchema, StoreError, StoreService};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::options::{Change, Defaults, SettingValue};
use crate::hub;

const DOCUMENT: &str = "acp-settings";

/// Startup consumes these in order. The model determines which efforts are available.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Preference {
    Model,
    Effort,
    Ultracode,
    Fast,
    Mode,
}

impl Preference {
    pub(super) fn per_agent(self) -> bool {
        matches!(self, Self::Model | Self::Effort)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Choice {
    key: String,
    value: Value,
    at: SystemTime,
    /// A reported mode supersedes a choice but cannot authorise a later switch.
    #[serde(default)]
    verify_only: bool,
}

impl Choice {
    // Deleting an entry would let an older copy win during document merge.
    fn cleared() -> Self {
        Self {
            key: String::new(),
            value: Value::Null,
            at: SystemTime::now(),
            verify_only: false,
        }
    }

    fn new(key: &str, value: &SettingValue) -> Self {
        Self {
            key: key.to_owned(),
            value: value_to_json(&value.to_value()),
            at: SystemTime::now(),
            verify_only: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Review {
    base: String,
    at: SystemTime,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Choices {
    agents: BTreeMap<String, BTreeMap<Preference, Choice>>,
    conversations: BTreeMap<String, BTreeMap<Preference, Choice>>,
    #[serde(default)]
    reviews: BTreeMap<String, Review>,
}

impl DocSchema for Choices {
    const FORMAT: &'static str = "ned.acp_settings";
    const VERSION: u32 = 1;
    const SAVE_DELAY: Duration = Duration::ZERO;

    fn merge(mut mine: Self, theirs: Self) -> Self {
        for (ours, others) in [
            (&mut mine.agents, theirs.agents),
            (&mut mine.conversations, theirs.conversations),
        ] {
            for (name, choices) in others {
                let kept = ours.entry(name).or_default();
                for (key, choice) in choices {
                    if kept.get(&key).is_none_or(|old| old.at < choice.at) {
                        kept.insert(key, choice);
                    }
                }
            }
        }
        for (name, review) in theirs.reviews {
            if mine.reviews.get(&name).is_none_or(|old| old.at < review.at) {
                mine.reviews.insert(name, review);
            }
        }
        mine
    }

    fn migrate(v: Value, from: u32) -> Result<Self, StoreError> {
        serde_json::from_value(v)
            .map_err(|err| StoreError::corrupt(Path::new(DOCUMENT), format!("{from}: {err}")))
    }
}

pub(crate) async fn load(store: &StoreService) {
    let _ = store.document::<Choices>(DOCUMENT).read().await;
}

/// The picker can reopen a conversation long after its buffer has been reused.
pub(crate) fn review_base(store: &StoreService, key: &str) -> Option<CheckpointRef> {
    let doc = store.document::<Choices>(DOCUMENT).get();
    CheckpointRef::parse(&doc.reviews.get(key)?.base)
}

pub(crate) fn remember_review(store: &StoreService, key: String, base: &CheckpointRef) {
    let review = Review {
        base: base.refname(),
        at: SystemTime::now(),
    };
    store.document::<Choices>(DOCUMENT).update(|doc| {
        doc.reviews.insert(key, review);
    });
}

pub(super) type Pending = BTreeMap<Preference, (Arc<str>, SettingValue)>;

fn conversation(agent: &str, native: &str) -> String {
    // A custom adapter name and a native id can both contain the separator.
    let agent = agent.replace('%', "%25").replace('/', "%2F");
    format!("{agent}/{native}")
}

pub(super) fn pending(store: &StoreService, agent: &str, open: &Open, configured: &Defaults) -> Pending {
    let doc = store.document::<Choices>(DOCUMENT).get();
    let mut pending = Pending::new();
    let choices = match open {
        Open::New => doc.agents.get(agent),
        Open::Saved(id) if ned_acp::sessions::valid_id(&id.0) => {
            doc.conversations.get(&conversation(agent, &id.0))
        }
        _ => None,
    };
    if let Some(choices) = choices {
        for (&kind, choice) in choices {
            if kind != Preference::Mode
                && (kind.per_agent() || !matches!(open, Open::New))
                && !configured.contains_key(choice.key.as_str())
                && let Some(value) = SettingValue::from_value(&value_from_json(&choice.value))
            {
                pending.insert(kind, (Arc::from(choice.key.as_str()), value));
            }
        }
    }
    pending
}

/// Use the saved-mode path, which applies mode last and blocks sending on refusal.
pub(super) fn mode(
    store: &StoreService,
    agent: &str,
    native: &str,
) -> Option<(Arc<str>, SettingValue, bool)> {
    let doc = store.document::<Choices>(DOCUMENT).get();
    let choice = doc
        .conversations
        .get(&conversation(agent, native))?
        .get(&Preference::Mode)?;
    let value = SettingValue::from_value(&value_from_json(&choice.value))?;
    Some((Arc::from(choice.key.as_str()), value, choice.verify_only))
}

pub(super) fn remember(cx: &mut Cx<'_>, id: SessionId, kind: Preference, change: &Change) {
    save(cx, id, kind, Choice::new(&change.key, &change.value));
}

pub(super) fn refused_mode(cx: &mut Cx<'_>, id: SessionId, key: &str, value: &SettingValue) {
    save(cx, id, Preference::Mode, Choice::new(key, value));
}

/// An unsolicited switch retires a prior grant. On reopen the adapter must
/// confirm the reported mode itself. A report alone cannot authorise a switch.
pub(super) fn reported_mode(cx: &mut Cx<'_>, id: SessionId, change: &Change) -> bool {
    let Some(name) = conversation_of(cx.editor(), id) else {
        return false;
    };
    let settings = cx.services().store.document::<Choices>(DOCUMENT);
    let doc = settings.get();
    let Some(old) = doc
        .conversations
        .get(&name)
        .and_then(|c| c.get(&Preference::Mode))
    else {
        return false;
    };
    if old.value.is_null() {
        return false;
    }
    let mut reported = Choice::new(&change.key, &change.value);
    if old.key == reported.key && old.value == reported.value {
        return old.verify_only;
    }
    reported.verify_only = true;
    settings.update(|doc| {
        doc.conversations
            .entry(name)
            .or_default()
            .insert(Preference::Mode, reported);
    });
    true
}

pub(super) fn forget_mode(cx: &mut Cx<'_>, id: SessionId) {
    save(cx, id, Preference::Mode, Choice::cleared());
}

/// A replacement list can reset the model and remove its effort setting.
/// Retire stale choices for this conversation only. New threads still use the user's defaults.
pub(super) fn reconcile(cx: &mut Cx<'_>, id: SessionId, current: &Defaults) {
    let Some(name) = conversation_of(cx.editor(), id) else {
        return;
    };
    let settings = cx.services().store.document::<Choices>(DOCUMENT);
    let doc = settings.get();
    let Some(choices) = doc.conversations.get(&name) else {
        return;
    };
    let stale = |kind: Preference, choice: &Choice| {
        kind.per_agent()
            && !choice.value.is_null()
            && current
                .get(choice.key.as_str())
                .is_none_or(|value| value_to_json(&value.to_value()) != choice.value)
    };
    if choices.iter().any(|(&kind, choice)| stale(kind, choice)) {
        settings.update(|doc| {
            if let Some(choices) = doc.conversations.get_mut(&name) {
                for (&kind, choice) in choices {
                    if stale(kind, choice) {
                        *choice = Choice::cleared();
                    }
                }
            }
        });
    }
}

fn conversation_of(ed: &ned_core::Editor, id: SessionId) -> Option<String> {
    let agent = &hub::session_ref(ed, id)?.kind;
    super::sessions::native(ed, super::session::buffer_of(ed, id)?)
        .filter(|native| ned_acp::sessions::valid_id(native))
        .map(|native| conversation(agent, &native))
}

fn save(cx: &mut Cx<'_>, id: SessionId, kind: Preference, choice: Choice) {
    let ed = cx.editor();
    let defaults = hub::session_ref(ed, id)
        .filter(|_| kind.per_agent())
        .map(|s| s.kind.to_string());
    let name = conversation_of(ed, id);
    if defaults.is_none() && name.is_none() {
        return;
    }
    cx.services().store.document::<Choices>(DOCUMENT).update(|doc| {
        if let Some(agent) = defaults {
            doc.agents.entry(agent).or_default().insert(kind, choice.clone());
        }
        if let Some(name) = name {
            doc.conversations.entry(name).or_default().insert(kind, choice);
        }
    });
}
