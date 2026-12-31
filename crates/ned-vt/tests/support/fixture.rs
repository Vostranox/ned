// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_vt::{TermConfig, TermSize, TerminalBackend, VtTerminal};

pub(crate) fn terminal(cols: u16, rows: u16) -> VtTerminal {
    VtTerminal::new(&TermConfig {
        size: TermSize::new(cols, rows, 8, 20),
        ..TermConfig::default()
    })
    .unwrap()
}
