// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `events.subscribe` replays events after `since` from a bounded ring. `events.lost` ends
//! the subscription. The subscriber must reread the state and subscribe again.
//! Even when the reader falls behind, the server waits for room to send the loss notice.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const EVENT: &str = "event";

pub const EVENTS_LOST: &str = "events.lost";

macro_rules! events {
    ($($name:literal, $doc:literal, $params:ty;)*) => {
        /// The events the editor publishes itself. Features and custom events join them through the ring.
        pub const KNOWN: &[(&str, &str)] = &[$(($name, $doc)),*];

        pub(crate) fn schemas(generator: &mut schemars::SchemaGenerator) -> serde_json::Value {
            serde_json::json!({
                $($name: {"doc": $doc, "params": generator.subschema_for::<$params>()}),*
            })
        }
    };
}

events! {
    "instance.stopping", "The editor is stopping: `{}`.", crate::methods::Empty;
    "buffer.opened", "A buffer was created: `{buffer, name, path?}`.", BufferEvent;
    "buffer.closed", "A buffer was killed: `{buffer}`.", BufferEvent;
    "buffer.saved", "A buffer was saved: `{buffer, path?}`.", BufferEvent;
    "edit_session.ended", "An edit session ended: `{buffer, finished}`.", EditSessionEnded;
}

/// An `event` notification's parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventParams {
    /// The subscription it belongs to.
    pub subscription: u64,
    /// The event's sequence number (resume with `since` = this).
    pub seq: u64,
    /// Its `noun.past_tense` name.
    pub name: String,
    /// Its parameters (a JSON object). When the event is about a buffer, `buffer` is that buffer.
    pub params: serde_json::Value,
}

/// An `events.lost` notification's parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsLostParams {
    /// The subscription that ended.
    pub subscription: u64,
    /// The sequence number the subscriber expected next.
    pub next_expected: u64,
    /// The oldest sequence number the ring still holds.
    pub oldest_available: u64,
}

/// `buffer.opened`, `buffer.closed` and `buffer.saved`'s parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BufferEvent {
    /// The buffer.
    pub buffer: u64,
    /// Its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The file it visits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `edit_session.ended`'s parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EditSessionEnded {
    /// The session's buffer.
    pub buffer: u64,
    /// Whether it finished (`C-c C-c`) rather than being cancelled.
    pub finished: bool,
}
