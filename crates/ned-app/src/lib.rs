// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Editor assembly for the GUI and headless harness. The GUI and `--test` start a core thread.
//! A headless `Harness` runs on the thread that creates it.

pub mod assemble;
pub mod check_config;
pub mod features;
pub mod headless;
pub mod render_cli;
pub mod runtime;
pub mod server;
