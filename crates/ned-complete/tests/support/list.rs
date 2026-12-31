// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_app::headless::Harness;

pub(crate) fn rows(h: &Harness) -> Vec<String> {
    list_lines(h, "completions")
        .into_iter()
        .filter(|(title, _)| !title)
        .map(|(_, line)| line.trim_end().to_owned())
        .collect()
}

/// Rendered lines with their group-title flag.
pub(crate) fn list_lines(h: &Harness, name: &str) -> Vec<(bool, String)> {
    h.core()
        .read(|r| {
            let ed = r.editor();
            let face = ed.reg.faces.id("completion-group-title");
            let Some(list) = ed.buffers.by_name(name).and_then(|b| ed.buffers.get(b)) else {
                return Vec::new();
            };
            let text = list.text().slice(0..list.text().len()).to_string();
            let mut at = 0;
            text.lines()
                .map(|line| {
                    let title = !line.is_empty()
                        && face.is_some()
                        && list.spans().at(at).and_then(|p| p.face) == face;
                    at += line.len() + 1;
                    (title, line.to_owned())
                })
                .collect()
        })
        .expect("the editor is free")
}
