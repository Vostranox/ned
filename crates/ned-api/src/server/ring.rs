// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core publishes events without waiting for space. Subscribers that fall behind
//! receive `events.lost` when possible and must resubscribe.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, WireId};
use ned_core::Editor;
use ned_core::event::bus::EventMirror;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_rpc::{Peer, PeerError, RawJson};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Map, Value as Json};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;

use ned_api_proto::events::{EVENT, EVENTS_LOST, EventsLostParams};

use crate::methods::to_json;

pub const CAPACITY: usize = 4096;

/// Bound the time a subscriber holds the ring lock.
const BATCH: usize = 256;

#[derive(Clone, Debug)]
pub struct ApiEvent {
    pub name: Arc<str>,
    pub params: RawJson,
}

#[derive(Debug)]
struct Ring {
    events: VecDeque<(u64, ApiEvent)>,
    next_seq: u64,
}

impl Ring {
    fn oldest(&self) -> u64 {
        self.events.front().map_or(self.next_seq, |(seq, _)| *seq)
    }
}

#[derive(Debug)]
struct Shared {
    ring: Mutex<Ring>,
    changed: Notify,
}

#[derive(Clone, Debug)]
pub struct ApiEvents {
    shared: Arc<Shared>,
}

impl Default for ApiEvents {
    fn default() -> Self {
        ApiEvents {
            shared: Arc::new(Shared {
                ring: Mutex::new(Ring {
                    events: VecDeque::with_capacity(CAPACITY),
                    next_seq: 1,
                }),
                changed: Notify::new(),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Lost {
    /// The oldest sequence number the ring holds, or the next one if empty.
    pub oldest: u64,
}

impl ApiEvents {
    pub fn publish(&self, event: ApiEvent) {
        {
            let mut ring = self.shared.ring.lock();
            if ring.events.len() == CAPACITY {
                ring.events.pop_front();
            }
            let seq = ring.next_seq;
            ring.next_seq += 1;
            ring.events.push_back((seq, event));
        }
        self.shared.changed.notify_waiters();
    }

    /// Sequence numbers start at one. Zero means nothing has been published.
    pub fn head(&self) -> u64 {
        self.shared.ring.lock().next_seq - 1
    }

    /// `from` is inclusive. A reader at the next sequence number is caught up.
    pub fn read_from(&self, from: u64, max: usize, out: &mut Vec<(u64, ApiEvent)>) -> Result<(), Lost> {
        let ring = self.shared.ring.lock();
        let oldest = ring.oldest();
        // A position past the next event comes from an earlier server, whose numbers mean nothing here.
        if from < oldest || from > ring.next_seq {
            return Err(Lost { oldest });
        }
        let skip = usize::try_from(from - oldest).unwrap_or(usize::MAX);
        out.extend(ring.events.iter().skip(skip).take(max).cloned());
        Ok(())
    }

    pub fn oldest(&self) -> u64 {
        self.shared.ring.lock().oldest()
    }

    fn changed(&self) -> Pin<Box<Notified<'_>>> {
        let mut notified = Box::pin(self.shared.changed.notified());
        // Registered now, so a publish before the first poll is not missed.
        notified.as_mut().enable();
        notified
    }
}

pub fn events(ed: &Editor) -> Option<ApiEvents> {
    ed.ext.get::<ApiEvents>().cloned()
}

struct Mirror(ApiEvents);

impl EventMirror for Mirror {
    fn event(&self, name: &str, buffer: Option<BufferId>, args: &[Value]) {
        let params = mirrored_params(buffer, args);
        match RawJson::encode(&params) {
            Ok(params) => self.0.publish(ApiEvent {
                name: Arc::from(name),
                params,
            }),
            Err(err) => tracing::warn!(target: "ned_api", %err, "event {name} has no JSON form"),
        }
    }
}

/// A map argument must not override the event's own buffer ID.
fn mirrored_params(buffer: Option<BufferId>, args: &[Value]) -> Json {
    let mut params = Map::new();
    match args {
        [Value::Map(fields)] => {
            for (key, value) in fields.iter() {
                params.insert(key.to_string(), to_json(value));
            }
        }
        [] => {}
        values => {
            params.insert("args".into(), Json::Array(values.iter().map(to_json).collect()));
        }
    }
    if let Some(buffer) = buffer {
        params.insert("buffer".into(), Json::from(buffer.to_wire()));
    }
    Json::Object(params)
}

pub(crate) fn mirror(reg: &mut Registrar<'_>, ring: ApiEvents) {
    ned_core::event::bus::mirror(reg, std::rc::Rc::new(Mirror(ring)));
}

#[derive(Serialize)]
struct EventNote<'a> {
    subscription: u64,
    seq: u64,
    name: &'a str,
    params: &'a RawJson,
}

pub(crate) struct Subscription {
    pub id: u64,
    pub from: u64,
    pub names: Vec<String>,
    pub stop: CancelToken,
}

/// A full connection queue ends the subscription even if the ring still holds the event.
pub(crate) async fn stream(ring: ApiEvents, peer: Peer, sub: Subscription) {
    let mut next = sub.from;
    let mut batch = Vec::with_capacity(BATCH);
    loop {
        let changed = ring.changed();
        if let Err(Lost { oldest }) = ring.read_from(next, BATCH, &mut batch) {
            lost(&peer, &sub, next, oldest).await;
            return;
        }
        let batch_was_empty = batch.is_empty();
        for (seq, event) in batch.drain(..) {
            next = seq + 1;
            if !selected(&sub.names, &event.name) {
                continue;
            }
            let note = EventNote {
                subscription: sub.id,
                seq,
                name: &event.name,
                params: &event.params,
            };
            match peer.try_notify(EVENT, &note) {
                Ok(()) => {}
                Err(PeerError::QueueFull) => {
                    lost(&peer, &sub, seq, ring.oldest()).await;
                    return;
                }
                Err(_) => return,
            }
        }
        if batch_was_empty {
            tokio::select! {
                () = changed => {}
                () = sub.stop.cancelled() => return,
                _ = peer.closed() => return,
            }
        } else if sub.stop.is_cancelled() {
            return;
        }
    }
}

/// Wait for the final notice to fit even when a full outbox caused the loss.
async fn lost(peer: &Peer, sub: &Subscription, next_expected: u64, oldest_available: u64) {
    let notice = EventsLostParams {
        subscription: sub.id,
        next_expected,
        oldest_available,
    };
    tokio::select! {
        biased;
        () = sub.stop.cancelled() => {}
        _ = peer.notify(EVENTS_LOST, &notice) => {}
    }
}

fn selected(names: &[String], name: &str) -> bool {
    names.is_empty()
        || names.iter().any(|want| {
            name == want
                || name
                    .strip_prefix(want.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(n: u64) -> ApiEvent {
        ApiEvent {
            name: Arc::from("test.fired"),
            params: RawJson::encode(&n).unwrap(),
        }
    }

    #[test]
    fn a_full_ring_drops_its_oldest_event() {
        let ring = ApiEvents::default();
        assert_eq!(ring.head(), 0);
        for n in 0..(CAPACITY as u64 + 10) {
            ring.publish(event(n));
        }
        assert_eq!(ring.head(), CAPACITY as u64 + 10);
        let mut out = Vec::new();
        assert_eq!(ring.read_from(1, 10, &mut out), Err(Lost { oldest: 11 }));
        ring.read_from(11, 3, &mut out).unwrap();
        assert_eq!(out.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), [11, 12, 13]);
        out.clear();
        ring.read_from(ring.head() + 1, 10, &mut out).unwrap();
        assert!(out.is_empty(), "nothing after the head");
    }

    #[test]
    fn a_position_of_an_earlier_server_is_lost() {
        let ring = ApiEvents::default();
        let mut out = Vec::new();
        assert_eq!(ring.read_from(50_001, 10, &mut out), Err(Lost { oldest: 1 }));
        ring.publish(event(1));
        assert_eq!(ring.read_from(50_001, 10, &mut out), Err(Lost { oldest: 1 }));
        ring.read_from(2, 10, &mut out).unwrap();
        assert!(out.is_empty(), "the next event is still to come");
    }
}
