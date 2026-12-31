// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Generational slot keys reject stale handles. Dense registry ids are never reused
//! during a run. [`WireId`] exposes both as stable `u64` values to Lua and ned-api.

use slotmap::{Key, KeyData};

pub trait WireId: Sized + Copy {
    fn to_wire(self) -> u64;

    /// A stale wire id still parses; the registry that owns the id rejects it on lookup.
    fn from_wire(v: u64) -> Option<Self>;
}

/// Bit 32 of a slotmap wire id: slotmap versions of live keys are odd, so `to_wire` always sets it.
const SLOT_VERSION_ODD: u64 = 1 << 32;

macro_rules! slot_ids {
    ($($(#[$doc:meta])* $name:ident;)*) => {
        slotmap::new_key_type! {
            $($(#[$doc])* pub struct $name;)*
        }
        $(
            impl WireId for $name {
                #[inline]
                fn to_wire(self) -> u64 {
                    self.data().as_ffi()
                }

                fn from_wire(v: u64) -> Option<Self> {
                    if v & SLOT_VERSION_ODD == 0 {
                        return None;
                    }
                    let id = Self::from(KeyData::from_ffi(v));
                    (!id.is_null()).then_some(id)
                }
            }
        )*
    };
}

slot_ids! {
    /// A buffer.
    BufferId;
    /// A view: a window, popup, float, prompt or preview showing a buffer.
    ViewId;
    /// A frame (an OS window).
    FrameId;
    /// An anchor (a marker) in a buffer.
    AnchorId;
    /// A stored decoration.
    DecorId;
    /// An item of a list buffer.
    ItemKey;
    /// A job (a child process).
    JobId;
    /// An editor timer.
    TimerId;
    /// A tracked task on the core thread.
    TaskId;
    /// An open prompt.
    PromptId;
    /// An agent session.
    SessionId;
    /// A terminal.
    TermId;
    /// An event subscription.
    SubId;
    /// A load unit: the owner of registrations, for rollback.
    UnitId;
    /// A git repository (one actor per worktree).
    RepoId;
    /// A language server.
    ServerId;
    /// A ned-api caller.
    CallerId;
    /// A picker session.
    PickerId;
}

macro_rules! dense_ids {
    ($($(#[$doc:meta])* $name:ident;)*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $name(pub u32);

            impl $name {
                #[inline]
                pub const fn index(self) -> usize {
                    self.0 as usize
                }
            }

            impl WireId for $name {
                #[inline]
                fn to_wire(self) -> u64 {
                    u64::from(self.0)
                }

                fn from_wire(v: u64) -> Option<Self> {
                    u32::try_from(v).ok().map(Self)
                }
            }
        )*
    };
}

dense_ids! {
    /// A command.
    CommandId;
    /// A keymap.
    KeymapId;
    /// A modal state.
    StateId;
    /// A major or minor mode.
    ModeId;
    /// An option.
    OptionId;
    /// A face.
    FaceId;
    /// A decoration namespace.
    NamespaceId;
    /// A language definition.
    LanguageId;
    /// An event kind.
    EventId;
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;

    use super::*;

    #[test]
    fn ids_round_trip_through_the_wire_and_other_values_are_rejected() {
        let mut map: SlotMap<BufferId, &str> = SlotMap::with_key();
        let a = map.insert("a");
        let b = map.insert("b");
        assert_ne!(a.to_wire(), b.to_wire());
        assert_eq!(BufferId::from_wire(a.to_wire()), Some(a));
        assert_eq!(BufferId::from_wire(b.to_wire()), Some(b));
        for never_an_id in [0, 7, BufferId::null().to_wire()] {
            assert_eq!(BufferId::from_wire(never_an_id), None, "{never_an_id}");
        }
        assert_eq!(CommandId::from_wire(CommandId(7).to_wire()), Some(CommandId(7)));
        assert_eq!(CommandId::from_wire(u64::MAX), None);
    }
}
