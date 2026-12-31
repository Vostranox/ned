// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI can send keys straight to the focused terminal's PTY. Bump [`RouteEpoch`]
//! first in `Editor::routing_changed` to invalidate published routes immediately.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ned_base::{InputSeq, ViewId};
use smallvec::SmallVec;

use crate::input::{InputEvent, KeyInput};
use crate::keys::Key;
use crate::term::TermHandle;

#[derive(Clone, Debug, Default)]
pub struct RouteEpoch(Arc<AtomicU64>);

impl RouteEpoch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    pub fn bump(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RouteMode {
    /// Char state: everything but the reserved chords goes to the program.
    Char,
    /// Passthrough sends keys outside the state's keymap to the program.
    Passthrough,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChordSet {
    keys: Box<[Key]>,
}

impl ChordSet {
    pub fn new(keys: impl IntoIterator<Item = Key>) -> Self {
        let mut keys: Vec<Key> = keys.into_iter().collect();
        keys.sort_unstable();
        keys.dedup();
        Self { keys: keys.into() }
    }

    pub fn contains(&self, k: &Key) -> bool {
        self.keys.binary_search(k).is_ok()
    }

    pub fn keys(&self) -> &[Key] {
        &self.keys
    }
}

#[derive(Clone)]
pub struct TermRoute {
    pub epoch: u64,
    pub view: ViewId,
    pub term: TermHandle,
    pub mode: RouteMode,
    pub reserved: Arc<ChordSet>,
    /// A prefix key or transient map is pending.
    pub prefix_pending: bool,
    pub recording_macro: bool,
    pub replay_pending: bool,
}

impl std::fmt::Debug for TermRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermRoute")
            .field("epoch", &self.epoch)
            .field("view", &self.view)
            .field("mode", &self.mode)
            .field("prefix_pending", &self.prefix_pending)
            .field("recording_macro", &self.recording_macro)
            .field("replay_pending", &self.replay_pending)
            .finish_non_exhaustive()
    }
}

impl TermRoute {
    /// The caller must also check focus and that the shown `routed_seq` has caught up
    /// with the last input sent through the core. Pass [`crate::KeyOrText::key`] as `chord`.
    pub fn may_bypass(&self, current_epoch: u64, chord: Option<&Key>) -> bool {
        self.epoch == current_epoch
            && !self.prefix_pending
            && !self.recording_macro
            && !self.replay_pending
            && chord.is_none_or(|k| !self.reserved.contains(k))
    }
}

#[derive(Default)]
pub struct HeldKeys(SmallVec<[HeldKey; 4]>);

impl std::fmt::Debug for HeldKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|key| key.press))
            .finish()
    }
}

struct HeldKey {
    code: SmallVec<[u8; 24]>,
    press: InputSeq,
    /// Only while the press and every repeat went straight to the program.
    direct: Option<TermHandle>,
}

impl HeldKey {
    fn release(self) -> Option<InputEvent> {
        if self.direct.is_some_and(|term| term.release_key(self.press)) {
            return None;
        }
        Some(InputEvent::KeyUp { press: self.press })
    }
}

impl HeldKeys {
    /// Once a repeat goes through the core, its release must follow even if the route reopens.
    pub fn dispatch(&mut self, seq: InputSeq, key: &mut KeyInput, term: Option<&TermHandle>) -> bool {
        let at = self.index(&key.code);
        if key.repeat {
            let Some(at) = at else { return false };
            let held = &mut self.0[at];
            key.press = held.press;
            let sent = term.is_some_and(|t| t.send_key(key));
            if !sent {
                held.direct = None;
            }
            return sent;
        }
        key.press = seq;
        let direct = term.filter(|t| t.send_key(key));
        let held = HeldKey {
            code: SmallVec::from_slice(key.code.as_bytes()),
            press: seq,
            direct: direct.cloned(),
        };
        if let Some(at) = at {
            self.0[at] = held;
        } else {
            self.0.push(held);
        }
        direct.is_some()
    }

    fn index(&self, code: &str) -> Option<usize> {
        self.0.iter().position(|k| k.code.as_slice() == code.as_bytes())
    }

    pub fn press(&self, code: &str) -> Option<InputSeq> {
        Some(self.0[self.index(code)?].press)
    }

    pub fn key_up(&mut self, code: &str) -> Option<InputEvent> {
        let at = self.index(code)?;
        self.0.swap_remove(at).release()
    }

    pub fn all_keys_up(&mut self) -> Vec<InputEvent> {
        self.0.drain(..).filter_map(HeldKey::release).collect()
    }
}
