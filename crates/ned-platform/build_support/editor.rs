// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Packed relocations cut startup reads and resident memory on Linux. The linker records
//! `GLIBC_ABI_DT_RELR` for glibc 2.36. The Windows GUI subsystem avoids opening a console,
//! so headless entry points attach to the parent console.
//! Linux linkers without packing support can ignore `-z pack-relative-relocs` with a warning.

use std::path::PathBuf;
use std::{env, fs, io};

#[allow(
    dead_code,
    reason = "the build script uses only the Windows resource of the icon module"
)]
#[path = "../src/icon.rs"]
mod icon;

#[path = "../src/product.rs"]
mod product;

#[path = "editor_resources.rs"]
mod editor_resources;

/// AppKit uses this name outside `ned.app`. Leave the bundle id and icon to the app bundle.
fn info_plist() -> String {
    let name = product::PRODUCT_NAME;
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
<dict>
\t<key>CFBundleName</key>
\t<string>{name}</string>
\t<key>CFBundleDisplayName</key>
\t<string>{name}</string>
\t<key>NSHighResolutionCapable</key>
\t<true/>
</dict>
</plist>
"
    )
}

pub(super) fn link() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../ned-platform/build_support/editor.rs");
    println!("cargo:rerun-if-changed=../ned-platform/src/product.rs");
    println!("cargo:rerun-if-changed=../ned-platform/src/icon.rs");
    println!("cargo:rerun-if-changed=../ned-platform/build_support/editor_resources.rs");
    println!("cargo:rerun-if-changed=../ned-platform/build_support/editor.rc");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "linux" && target_env == "gnu" {
        println!("cargo:rustc-link-arg-bin=ned-editor=-Wl,-z,pack-relative-relocs");
    }
    if target_os == "macos" {
        let plist = output_dir()?.join("ned-editor-Info.plist");
        fs::write(&plist, info_plist())?;
        println!(
            "cargo:rustc-link-arg-bin=ned-editor=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            plist.display()
        );
    }
    if target_os == "windows" {
        let out = output_dir()?;
        editor_resources::link(&out, target_env == "msvc")?;
        if target_env == "msvc" {
            println!("cargo:rustc-link-arg-bin=ned-editor=/SUBSYSTEM:WINDOWS");
            println!("cargo:rustc-link-arg-bin=ned-editor=/ENTRY:mainCRTStartup");
            // The console client takes just the icon. GNU linkers cannot use a raw .res file.
            let res = out.join("ned-icon.res");
            match fs::write(&res, icon::windows_resource()) {
                Ok(()) => println!("cargo:rustc-link-arg-bin=ned={}", res.display()),
                Err(err) => println!(
                    "cargo:warning=ned.exe gets no icon: cannot write {}: {err}",
                    res.display()
                ),
            }
        } else {
            println!("cargo:rustc-link-arg-bin=ned-editor=-Wl,--subsystem,windows");
        }
    }
    Ok(())
}

fn output_dir() -> io::Result<PathBuf> {
    env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("missing Cargo OUT_DIR"))
}
