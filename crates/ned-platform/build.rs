// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Pre-render the Dock icon for macOS launches outside `ned.app` to avoid delaying the first frame.

use std::path::PathBuf;
use std::{env, fs};

#[allow(dead_code, reason = "the build script uses only the PNG of the icon module")]
#[path = "src/icon.rs"]
mod icon;

/// The Dock icon's size in pixels: the Dock's largest tile (128 points) on a Retina display.
const DOCK_ICON: u32 = 256;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon.rs");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" || env::var_os("CARGO_FEATURE_GUI").is_none() {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap_or_default()).join("dock-icon.png");
    if let Err(err) = fs::write(&out, icon::png(DOCK_ICON, icon::Shape::Mac)) {
        panic!("cannot write {}: {err}", out.display());
    }
}
