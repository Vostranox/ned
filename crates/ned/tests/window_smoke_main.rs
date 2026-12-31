// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The windowed checks whose UI host must own the process's main thread, as macOS's AppKit requires.
//! Libtest runs tests on threads of its own, so this is a program with `harness = false`.
//! Where the UI can run on any thread, `window_smoke_ui` runs all but `quick` under sway.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

#[path = "window_smoke_ui.rs"]
#[allow(
    dead_code,
    unused_imports,
    reason = "only the UI host and the checks below run from here; the rest are libtest's tests there"
)]
mod ui;

const CHECKS: &[(&str, ui::host::Check, fn())] = &[
    (
        "smoke_decorations",
        ui::host::Check::Decorations,
        ui::decorations_without_compositor,
    ),
    (
        "smoke_render_backend",
        ui::host::Check::RenderBackend,
        ui::render_backend_without_compositor,
    ),
    ("smoke_blur", ui::host::Check::Blur, ui::blur_without_compositor),
    (
        "smoke_quick",
        ui::host::Check::Quick,
        ui::quick_without_compositor,
    ),
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ui_on_main_thread = ned_platform::gui::window::UI_ON_MAIN_THREAD;
    if args.iter().any(|arg| arg == "--list") {
        // libtest's listing, which xtask reads to find the program that holds a check.
        if ui_on_main_thread && args.iter().any(|arg| arg == "--ignored") {
            for (name, ..) in CHECKS {
                println!("{name}: test");
            }
        }
        return;
    }
    let Some((_, check, steps)) = CHECKS
        .iter()
        .find(|(name, ..)| args.iter().any(|arg| arg == name))
    else {
        return;
    };
    if !ui_on_main_thread {
        return;
    }
    if std::env::var_os(ui::ROLE).is_some() {
        ui::host::run(*check);
    } else {
        steps();
    }
}
