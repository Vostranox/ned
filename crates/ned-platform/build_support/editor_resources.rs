// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::Path;
use std::process::Command;
use std::{env, fs, io};

pub(super) fn link(out: &Path, msvc: bool) -> io::Result<()> {
    let script = format!(
        include_str!("editor.rc"),
        name = super::product::PRODUCT_NAME,
        major = env!("CARGO_PKG_VERSION_MAJOR"),
        minor = env!("CARGO_PKG_VERSION_MINOR"),
        patch = env!("CARGO_PKG_VERSION_PATCH"),
        version = env!("CARGO_PKG_VERSION"),
    );
    fs::write(out.join("editor.rc"), script)?;
    fs::write(out.join("editor.ico"), super::icon::ico())?;
    // The cross check compiles the resources but never links. Zig can read the script for
    // every Windows target without a separate LLVM or Windows SDK installation.
    println!("cargo:rerun-if-env-changed=NED_CHECK_ZIG");
    if let Some(zig) = env::var_os("NED_CHECK_ZIG") {
        return compile(
            Command::new(zig).args(["rc", "/fo", "editor.res", "editor.rc"]),
            out,
        );
    }
    let target = env::var("TARGET").map_err(io::Error::other)?;
    let resource = if msvc { "editor.res" } else { "editor.o" };
    let mut compiler = if msvc {
        let mut rc = cc::windows_registry::find(&target, "rc.exe").unwrap_or_else(|| Command::new("llvm-rc"));
        rc.args(["/fo", resource, "editor.rc"]);
        rc
    } else {
        let mut rc = if env::var("HOST").as_deref() == Ok(&target) {
            Command::new("windres")
        } else {
            // LLVM names COFF targets by their BFD format.
            let format = match target.split('-').next() {
                Some("x86_64") => "pe-x86-64",
                Some("i686") => "pe-i386",
                Some("aarch64") => "pe-aarch64-little",
                _ => {
                    return Err(io::Error::other(format!(
                        "unknown Windows resource target {target}"
                    )));
                }
            };
            let mut rc = Command::new("llvm-windres");
            rc.arg(format!("--target={format}"));
            rc
        };
        rc.args(["-O", "coff", "-i", "editor.rc", "-o", resource]);
        rc
    };
    compile(&mut compiler, out)?;
    println!(
        "cargo:rustc-link-arg-bin=ned-editor={}",
        out.join(resource).display()
    );
    Ok(())
}

fn compile(compiler: &mut Command, out: &Path) -> io::Result<()> {
    let status = compiler.current_dir(out).status()?;
    if !status.success() {
        return Err(io::Error::other(format!("{compiler:?} exited with {status}")));
    }
    Ok(())
}
