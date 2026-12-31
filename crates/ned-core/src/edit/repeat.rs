// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::borrow::Cow;

use super::MAX_REPEATED;
use crate::command::{CmdError, Invocation};
use crate::cx::Cx;
use crate::select::ops::check_block_insert;

pub fn cursors(cx: &mut Cx<'_>, inv: &Invocation) -> usize {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    ed.views.get(inv.view).map_or(1, |v| v.sels.len())
}

pub fn times(count: i64) -> Result<usize, CmdError> {
    usize::try_from(count).map_err(|_| CmdError::user(format!("Negative repetition argument {count}")))
}

pub fn fits(len: usize, n: usize, cursors: usize) -> Result<(), CmdError> {
    let total = len.checked_mul(n).and_then(|t| t.checked_mul(cursors.max(1)));
    match total {
        Some(total) if total <= MAX_REPEATED => Ok(()),
        _ => Err(CmdError::user(format!(
            "A count of {n} asks for more than {} MiB of text",
            MAX_REPEATED >> 20
        ))),
    }
}

pub fn repeated(piece: &str, n: usize, cursors: usize) -> Result<String, CmdError> {
    fits(piece.len(), n, cursors)?;
    Ok(piece.repeat(n))
}

/// Include padding in the size limit when a block is first edited.
pub fn replacement<'a>(
    cx: &mut Cx<'_>,
    inv: &Invocation,
    text: &'a str,
    n: usize,
) -> Result<Cow<'a, str>, CmdError> {
    let count = check_block_insert(cx.editor(), inv, text.len().saturating_mul(n))?;
    match n {
        1 => {
            fits(text.len(), 1, count)?;
            Ok(Cow::Borrowed(text))
        }
        _ => repeated(text, n, count).map(Cow::Owned),
    }
}

/// Zero must skip the edit so it cannot delete the selection.
pub fn typed<'a>(cx: &mut Cx<'_>, inv: &Invocation, text: &'a str) -> Result<Option<Cow<'a, str>>, CmdError> {
    match times(inv.prefix.numeric())? {
        0 => Ok(None),
        n => replacement(cx, inv, text, n).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_too_large_to_build_are_refused() {
        assert_eq!(repeated("ab", 3, 2).ok().as_deref(), Some("ababab"));
        assert!(repeated("\n", 40_000_000_000, 1).is_err(), "40 GB of line breaks");
        assert!(repeated("x", MAX_REPEATED, 2).is_err(), "too much at two cursors");
        assert!(repeated("x", usize::MAX, usize::MAX).is_err(), "no overflow");
    }
}
