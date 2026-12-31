// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#[path = "../ned-platform/build_support/editor.rs"]
mod editor;

fn main() -> std::io::Result<()> {
    editor::link()
}
