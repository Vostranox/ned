// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Command classes determine the initial lane and the snapshot scopes invalidated by a write.
//! Superproject pulls take the Write lane because they also update the index.

use crate::repo::refresh::Scopes;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct Classes: u16 {
        const READ = 1;
        /// Would refresh the index without `GIT_OPTIONAL_LOCKS=0`.
        const READ_INDEX = 1 << 1;
        /// Takes `index.lock`.
        const INDEX = 1 << 2;
        const WORKTREE = 1 << 3;
        const REFS = 1 << 4;
        const CONFIG = 1 << 5;
        const NETWORK = 1 << 6;
        const EDITOR = 1 << 7;
        const SEQUENCER = 1 << 8;
        /// A module transfer runs beside superproject writes, even when it updates gitlinks.
        const SUBMODULES = 1 << 9;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    Read,
    /// Writes: first in, first out, never cancelled implicitly.
    Write,
    /// Keeps the Write lane if Git holds `index.lock`.
    Editor,
    /// One command per remote, with a separate queue for submodule transfers.
    Network,
    /// Checkpoints: on a temporary index, one at a time.
    Checkpoint,
}

impl Classes {
    pub fn is_read(self) -> bool {
        !self.is_empty() && (Classes::READ | Classes::READ_INDEX).contains(self)
    }

    pub fn lane(self) -> Lane {
        if self.is_read() {
            Lane::Read
        } else if self.contains(Classes::NETWORK)
            && (self.contains(Classes::SUBMODULES) || !self.intersects(Classes::INDEX | Classes::WORKTREE))
        {
            Lane::Network
        } else {
            Lane::Write
        }
    }

    pub fn affected(self) -> Scopes {
        let mut scopes = Scopes::empty();
        if self.contains(Classes::INDEX) {
            // Index changes can signal rebase progress. Cover the same scopes as the watch event.
            scopes |= Scopes::STATUS | Scopes::UNSTAGED | Scopes::STAGED | Scopes::SEQUENCE;
        }
        if self.contains(Classes::WORKTREE) {
            scopes |= Scopes::STATUS | Scopes::UNSTAGED;
        }
        if self.contains(Classes::REFS) {
            scopes |= Scopes::HEAD
                | Scopes::STATUS
                | Scopes::STAGED
                | Scopes::REFS
                | Scopes::LOGS
                | Scopes::STASHES;
        }
        // Network operations invalidate local refs through `REFS`.
        if self.contains(Classes::CONFIG) {
            scopes |= Scopes::CONFIG_CHANGE;
        }
        if self.intersects(Classes::EDITOR | Classes::SEQUENCER) {
            scopes |= Scopes::all();
        }
        scopes
    }
}
