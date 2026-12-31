// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Each buffer has at most one open transaction. Edits change the rope immediately.
//! Flush before reading derived state in the edited range. Rollback leaves previously
//! committed segments intact.

pub mod commit;
pub mod merge;
pub mod open_tx;
pub mod prepared;
pub mod readonly;
pub mod repeat;

pub use self::open_tx::{
    Caps, EditError, Explicit, OpenTx, Origin, TxOwner, TxRef, abort_explicit, begin_explicit,
    check_prepared, end_explicit, flush_reaching, reaches,
};
pub use self::prepared::{PASTE_ON_POOL, prepare_on_pool};
use crate::registry::{RegisterError, Registrar};

/// Maximum total bytes of text a counted insertion may generate, including padding.
pub const MAX_REPEATED: usize = 64 << 20;

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
