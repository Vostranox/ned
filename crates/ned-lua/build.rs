// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Embed the runtime Lua sources and, on Lua 5.4, their bytecode with debug info.
//! If compilation fails, loading the source at runtime reports the error.

#![allow(
    clippy::disallowed_methods,
    reason = "the crate's bans protect the core thread; a build script runs in cargo and may read files"
)]
#![expect(
    clippy::expect_used,
    reason = "a build script stops at the first failure, and cargo shows its message"
)]

mod directory;

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let root = manifest.join("../../runtime/lua");
    println!("cargo:rerun-if-changed={}", root.display());
    println!("cargo:rerun-if-changed=directory.rs");

    let mut files = Vec::new();
    collect(&root, &root, &mut files);
    files.sort();

    let compiler = env::var_os("CARGO_FEATURE_LUA54").map(|_| mlua::Lua::new());
    let dumps = out.join("luac");
    fs::create_dir_all(&dumps).expect("OUT_DIR is writable");
    let mut table = String::from("&[\n");
    for (i, (name, path)) in files.iter().enumerate() {
        let path = path.canonicalize().expect("a listed runtime file exists");
        let bytecode = compiler
            .as_ref()
            .and_then(|lua| dump(lua, name, &path))
            .map_or_else(
                || "None".to_owned(),
                |(code, start, end)| {
                    let file = dumps.join(format!("{i}.luac"));
                    fs::write(&file, code).expect("OUT_DIR is writable");
                    format!(
                        "Some(Bytecode {{ code: include_bytes!({:?}), name: {start}..{end} }})",
                        file.display()
                    )
                },
            );
        writeln!(
            table,
            "    ({name:?}, include_str!({:?}), {bytecode}),",
            path.display()
        )
        .expect("writing to a String");
    }
    table.push_str("]\n");
    fs::write(out.join("runtime_lua.rs"), table).expect("OUT_DIR is writable");
}

/// The range includes the chunk name's size prefix so `embed` can replace both.
/// In Lua 5.4's `ldump.c` the name follows the header and the main function's upvalue count.
fn dump(lua: &mlua::Lua, name: &str, path: &Path) -> Option<(Vec<u8>, usize, usize)> {
    let source = fs::read(path).expect("a listed runtime file is readable");
    let chunk = format!("@{name}");
    let function = lua
        .load(source)
        .set_name(chunk.as_str())
        .set_mode(mlua::chunk::ChunkMode::Text)
        .into_function()
        .ok()?;
    // Keep debug info so tracebacks and help point to the same lines as the source.
    let code = function.dump(false);
    // The signature, version 5.4, format, LUAC_DATA, three sizes, then LUAC_INT and LUAC_NUM of those sizes.
    if !code.starts_with(b"\x1bLua\x54") || code.len() < 15 {
        return None;
    }
    let mut at = 15 + usize::from(code[13]) + usize::from(code[14]) + 1;
    // `dumpSize`: 7 bits a byte, the most significant first, the last byte marked with 0x80.
    let start = at;
    let mut size = 0usize;
    loop {
        let byte = *code.get(at)?;
        at += 1;
        size = (size << 7) | usize::from(byte & 0x7f);
        if byte & 0x80 != 0 {
            break;
        }
    }
    let end = at + size.checked_sub(1)?;
    (code.get(at..end)? == chunk.as_bytes()).then_some((code, start, end))
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) {
    for path in directory::paths(dir) {
        let relative = path
            .strip_prefix(root)
            .expect("entries lie below the root")
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if path.is_dir() {
            // `meta/` contains only generated LuaLS stubs.
            if relative != "meta" {
                collect(root, &path, files);
            }
        } else if path.extension().is_some_and(|e| e == "lua") {
            files.push((relative, path));
        }
    }
}
