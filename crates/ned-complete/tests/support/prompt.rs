// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_app::headless::Harness;

pub(crate) fn prompt_input(h: &Harness) -> String {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let prompt = ned_core::prompt::buffer::innermost(ed, ed.focused_frame()?)?;
            ned_core::prompt::buffer::input(ed, prompt)
        })
        .expect("free")
        .unwrap_or_default()
}
