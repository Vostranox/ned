// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_api_proto::errors::exit;
use ned_platform::{ipc, path};

const GUI: &str = "ned-editor";

/// Resolve symlinks first so a linked `ned` finds its own installation's `ned-editor`.
pub fn gui_binary() -> PathBuf {
    path::current_exe()
        .and_then(|exe| gui_beside(&exe))
        .unwrap_or_else(|| PathBuf::from(GUI))
}

fn gui_beside(exe: &Path) -> Option<PathBuf> {
    let gui = exe
        .parent()?
        .join(format!("{GUI}{}", std::env::consts::EXE_SUFFIX));
    gui.is_file().then_some(gui)
}

/// Unix replaces the client process. Windows waits and exits with the editor's status.
/// Returns only if the hand-off fails.
pub fn gui(args: &[OsString]) -> i32 {
    let program = gui_binary();
    let err = ipc::exec(&program, args);
    eprintln!("ned: cannot start {}: {err}", program.display());
    exit::FAILED
}
