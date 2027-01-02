// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::ops::Range;

use ned_base::Pos;
use ned_core::command::{Args, CmdError, CmdResult, Invocation};
use ned_core::cx::Cx;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::select::ops::SuspendedRegion;
use ned_core::select::run_each;
use ned_text::Text;

use crate::insert::edit_error;
use crate::motion::text_of;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Number {
    /// Byte range in the searched slice, including any decimal sign or hexadecimal prefix.
    range: Range<usize>,
    value: Option<i128>,
    form: Form,
    /// Digit count excluding the sign or prefix.
    digits: usize,
}

/// Hex and zero-padded decimal values keep their digit count as a minimum width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    Decimal { padded: bool },
    Hex { upper: bool, prefix: [u8; 2] },
}

/// Initial radius in bytes.
const NUMBER_WINDOW: usize = 64;

/// Grow the window to avoid reading a whole long line. The number's range is relative
/// to the returned window start.
fn number_near(text: &Text, line: Range<Pos>, head: Pos) -> Option<(Pos, Number)> {
    let head = head.min(line.end);
    let mut reach = NUMBER_WINDOW;
    loop {
        let start = text.floor_char_boundary(head.saturating_sub(reach).max(line.start));
        let end = text.floor_char_boundary(head.saturating_add(reach).min(line.end));
        let body = text.slice(start..end).to_cow();
        let at = head - start;
        let found = number_in(&body, at);
        // `number_in` looks back over the word at the cursor: one reaching the window's start may go on.
        let left = body[..at].strip_prefix('-').unwrap_or(&body[..at]);
        let cut_before = start > line.start && left.as_bytes().iter().all(u8::is_ascii_alphanumeric);
        // At the window edge, `0x` can look like decimal zero until the first hex digit arrives.
        let cut_after = end < line.end
            && found
                .as_ref()
                .is_none_or(|n| n.range.end == body.len() || matches!(&body[n.range.start..], "0x" | "0X"));
        if !cut_before && !cut_after {
            return found.map(|n| (start, n));
        }
        reach = reach.saturating_mul(2);
    }
}

fn number_in(line: &str, at: usize) -> Option<Number> {
    let b = line.as_bytes();
    let mut start = at.min(b.len());
    while start > 0 && b[start - 1].is_ascii_alphanumeric() {
        start -= 1;
    }
    let mut i = start;
    while i < b.len() {
        if b[i] == b'0'
            && matches!(b.get(i + 1), Some(b'x' | b'X'))
            && b.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            let digits_end = i + 2 + b[i + 2..].iter().take_while(|c| c.is_ascii_hexdigit()).count();
            if digits_end > at {
                let digits = &line[i + 2..digits_end];
                let value = u64::from_str_radix(digits, 16).ok().map(i128::from);
                return Some(Number {
                    range: i..digits_end,
                    value,
                    form: Form::Hex {
                        upper: digits.chars().any(|c| c.is_ascii_uppercase()),
                        prefix: [b[i], b[i + 1]],
                    },
                    digits: digits.len(),
                });
            }
            i = digits_end;
            continue;
        }
        if b[i].is_ascii_digit() {
            let end = i + b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            if end > at {
                let negative = i > 0
                    && b[i - 1] == b'-'
                    && !line[..i - 1]
                        .ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | ')' | ']' | '}'));
                let digits = &line[i..end];
                let range = if negative { i - 1..end } else { i..end };
                return Some(Number {
                    value: line[range.clone()].parse().ok(),
                    range,
                    form: Form::Decimal {
                        padded: digits.len() > 1 && digits.starts_with('0'),
                    },
                    digits: digits.len(),
                });
            }
            i = end;
            continue;
        }
        i += 1;
    }
    None
}

/// Only used beyond i128. The cursor index times a prefix cannot change the sign here.
fn large_decimal(raw: &str, delta: i128, padded: bool) -> Option<String> {
    let negative = raw.starts_with('-');
    let mut carry = if negative { -delta } else { delta };
    let mut digits = raw.trim_start_matches('-').as_bytes().to_vec();
    for d in digits.iter_mut().rev() {
        carry += i128::from(*d - b'0');
        *d = b'0' + carry.rem_euclid(10) as u8;
        carry = carry.div_euclid(10);
        if carry == 0 {
            break;
        }
    }
    if carry > 0 {
        digits.insert(0, b'1');
    } else if !padded && digits[0] == b'0' {
        digits.remove(0);
    }
    if negative {
        digits.insert(0, b'-');
    }
    String::from_utf8(digits).ok()
}

fn bumped(number: &Number, delta: i128, raw: &str) -> Option<String> {
    let Some(value) = number.value.and_then(|v| v.checked_add(delta)) else {
        return match number.form {
            Form::Decimal { padded } => large_decimal(raw, delta, padded),
            Form::Hex { .. } => None,
        };
    };
    Some(match number.form {
        Form::Decimal { padded } => {
            let width = if padded { number.digits } else { 0 };
            let sign = if value < 0 { "-" } else { "" };
            format!("{sign}{:0width$}", value.unsigned_abs())
        }
        Form::Hex { upper, prefix } => {
            // Hexadecimal numbers wrap as unsigned 64-bit values.
            let wrapped = u64::try_from(value.rem_euclid(1 << 64)).unwrap_or(0);
            let width = number.digits;
            let digits = if upper {
                format!("{wrapped:0width$X}")
            } else {
                format!("{wrapped:0width$x}")
            };
            format!("{}{}{digits}", char::from(prefix[0]), char::from(prefix[1]))
        }
    })
}

fn too_wide() -> CmdError {
    CmdError::user("Hexadecimal number exceeds 64 bits")
}

fn add_to_numbers(cx: &mut Cx<'_>, inv: &Invocation, delta: impl Fn(usize) -> i128) -> CmdResult {
    // A failure in one run_each body leaves edits at other cursors intact.
    let ed = cx.editor();
    crate::stale::check_view(ed, inv)?;
    ed.flush(inv.buffer);
    let text = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(ned_core::edit::prepared::changed)?
        .text();
    let sels = ed.views[inv.view].sels.as_slice();
    let mut targets = Vec::with_capacity(sels.len());
    for (i, sel) in sels.iter().enumerate() {
        inv.cancel.check()?;
        let line = text.line_range(text.line_of(sel.head));
        let target = number_near(text, line, sel.head);
        if delta(i) != 0
            && target
                .as_ref()
                .is_some_and(|(_, n)| n.value.is_none() && matches!(n.form, Form::Hex { .. }))
        {
            return Err(too_wide());
        }
        targets.push(target);
    }
    if targets.iter().all(Option::is_none) {
        return Err(CmdError::user("No number at point"));
    }
    let active = SuspendedRegion::for_heads(cx, inv)?;
    // Visit right to left. Cursors aimed at the same number follow the
    // winning edit to its final digit, even if it gains or loses a digit.
    let mut last = None;
    let result = run_each(cx, inv, |s| {
        let index = s.index();
        let Some((start, number)) = &targets[index] else {
            return Ok(());
        };
        let range = start + number.range.start..start + number.range.end;
        if let Some((owner, previous, head)) = &last
            && Some(*owner) == s.last_edit_index()
            && previous == &range
        {
            s.set_head(*head);
            return Ok(());
        }
        let delta = delta(index);
        if delta == 0 {
            s.set_head(range.end - 1);
            return Ok(());
        }
        let new = {
            let text = text_of(s).ok_or_else(ned_core::edit::prepared::changed)?;
            bumped(number, delta, &text.slice(range.clone()).to_cow()).ok_or_else(too_wide)?
        };
        s.replace(range.clone(), &new).map_err(edit_error)?;
        let head = range.start + new.len().saturating_sub(1);
        s.set_head(head);
        last = Some((index, range, head));
        Ok(())
    });
    if (result.is_err() || last.is_none())
        && let Some(saved) = active
    {
        saved.restore(cx.editor(), inv.view);
    }
    result
}

fn count(inv: &Invocation) -> i128 {
    i128::from(inv.prefix.numeric())
}

fn increment_number(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = count(inv);
    add_to_numbers(cx, inv, |_| n)
}

fn decrement_number(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = count(inv);
    add_to_numbers(cx, inv, |_| -n)
}

fn increment_by_index(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let n = count(inv);
    add_to_numbers(cx, inv, |i| {
        n.saturating_mul(i128::try_from(i).unwrap_or(i128::MAX))
    })
}

const COMMANDS: &[crate::SyncCommand] = &[
    (
        "edit.increment_number",
        "Add N to the number at or after every cursor (decimal or 0x hex, keeping its width).",
        increment_number,
    ),
    (
        "edit.decrement_number",
        "Subtract N from the number at or after every cursor (decimal or 0x hex, keeping its width).",
        decrement_number,
    ),
    (
        "cursors.increment",
        "Add each cursor's index times N to the number at or after it: 1 1 1 becomes 1 2 3.",
        increment_by_index,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::install_per_selection_edits(reg, COMMANDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bump(line: &str, at: usize, delta: i128) -> Option<String> {
        let n = number_in(line, at)?;
        Some(format!(
            "{}{}{}",
            &line[..n.range.start],
            bumped(&n, delta, &line[n.range.clone()])?,
            &line[n.range.end..]
        ))
    }

    #[test]
    fn numbers_grow_in_their_own_form() {
        assert_eq!(bump("x = 9;", 0, 1).as_deref(), Some("x = 10;"));
        assert_eq!(
            bump("007", 1, 1).as_deref(),
            Some("008"),
            "zero-padded keeps its width"
        );
        assert_eq!(bump("099", 0, 1).as_deref(), Some("100"));
        assert_eq!(bump("a -3 b", 0, 5).as_deref(), Some("a 2 b"), "the sign counts");
        assert_eq!(bump("0x0f", 0, 1).as_deref(), Some("0x10"));
        assert_eq!(
            bump("0xFF", 3, 1).as_deref(),
            Some("0x100"),
            "upper-case digits stay"
        );
        assert_eq!(
            bump("v1 v2", 3, 1).as_deref(),
            Some("v1 v3"),
            "the number under the cursor"
        );
        assert_eq!(bump("nothing", 0, 1), None);
    }

    fn near(text: &str, head: Pos) -> Option<(Range<Pos>, i128)> {
        let text = Text::from(text);
        let line = text.line_range(0);
        let (start, n) = number_near(&text, line, head)?;
        Some((start + n.range.start..start + n.range.end, n.value?))
    }

    #[test]
    fn a_long_line_is_read_around_the_cursor() {
        let pad = "x ".repeat(5_000);
        let line = format!("{pad}a 42 b{pad}");
        let at = pad.len();
        assert_eq!(
            near(&line, at),
            Some((at + 2..at + 4, 42)),
            "the number by the cursor"
        );
        let far = format!("a {pad}-7");
        assert_eq!(
            near(&far, 0),
            Some((far.len() - 2..far.len(), -7)),
            "the first number after it, signed"
        );
        let word = format!("{}5 {pad}", "a".repeat(300));
        assert_eq!(
            near(&word, 150),
            Some((300..301, 5)),
            "a word longer than the window holds it"
        );
        assert_eq!(near(&pad, 10), None);
    }

    #[test]
    fn decrement_to_the_minimum_can_be_reversed() {
        let original = (-i128::MAX).to_string();
        let min = bump(&original, 0, -1).unwrap();
        assert_eq!(bump(&min, 0, 1), Some(original));
    }
}
