// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

/// The echo area can wrap in the middle of a word.
pub(crate) fn rows_joined(screen: &str) -> String {
    screen.replace('\n', "")
}

pub(crate) fn asks_to_overwrite(screen: &str) -> bool {
    rows_joined(screen).contains("overwrite?")
}
