// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Query-replace follows the standard syntax table, where `$` and `%` are word characters.

use std::borrow::Cow;

use ned_base::case::{is_lower, is_upper};

use super::standard;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CaseAction {
    NoChange,
    AllCaps,
    CapitalizeInitials,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReplaceCasing {
    pub case_replace: bool,
    pub search_folded: bool,
}

impl ReplaceCasing {
    /// The action for replacing `matched` (the template is expanded before it is cased).
    pub fn action(self, matched: &str) -> CaseAction {
        if self.case_replace && self.search_folded {
            case_action(matched)
        } else {
            CaseAction::NoChange
        }
    }
}

pub fn case_action(matched: &str) -> CaseAction {
    let (mut some_multiletter_word, mut some_lowercase) = (false, false);
    let (mut some_uppercase, mut some_nonuppercase_initial) = (false, false);
    let mut prev = '\n';
    for c in matched.chars() {
        let after_word = is_word(prev);
        if is_lower(c) {
            some_lowercase = true;
            if after_word {
                some_multiletter_word = true;
            } else {
                some_nonuppercase_initial = true;
            }
        } else if is_upper(c) {
            some_uppercase = true;
            some_multiletter_word |= after_word;
        } else if !after_word {
            some_nonuppercase_initial = true;
        }
        prev = c;
    }
    if !some_lowercase && some_multiletter_word {
        CaseAction::AllCaps
    } else if !some_nonuppercase_initial && some_multiletter_word {
        CaseAction::CapitalizeInitials
    } else if !some_nonuppercase_initial && some_uppercase {
        CaseAction::AllCaps
    } else {
        CaseAction::NoChange
    }
}

pub fn apply(action: CaseAction, replacement: &str) -> Cow<'_, str> {
    match action {
        CaseAction::NoChange => Cow::Borrowed(replacement),
        CaseAction::AllCaps => Cow::Owned(replacement.to_uppercase()),
        CaseAction::CapitalizeInitials => {
            let mut out = String::with_capacity(replacement.len());
            let mut prev = '\n';
            for c in replacement.chars() {
                if is_word(c) && !is_word(prev) {
                    out.extend(c.to_uppercase());
                } else {
                    out.push(c);
                }
                prev = c;
            }
            Cow::Owned(out)
        }
    }
}

pub fn is_word(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || c == '$' || c == '%';
    }
    let code = u32::from(c);
    let at = standard::WORD.partition_point(|&(_, last)| last < code);
    standard::WORD.get(at).is_some_and(|&(first, _)| first <= code)
}
