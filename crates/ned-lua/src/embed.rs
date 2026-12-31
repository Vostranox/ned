// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only embedded runtime files may load as bytecode. User files and `load` stay text-only.
//! If the Lua build rejects the bytecode, compile the embedded source instead.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use mlua::chunk::ChunkMode;
use mlua::{Function, Lua};
use ned_core::editor::Editor;
use ned_core::files::visit::resolve_path;
use ned_core::keymap;
use ned_core::keymap::source::OriginFile;
use ned_core::registry::{RegisterError, Registrar};

/// The name range includes its size prefix and the `@<path>` bytes.
struct Bytecode {
    code: &'static [u8],
    name: Range<usize>,
}

impl Bytecode {
    /// Tracebacks use the name stored in the dump, which can differ from the load site's name.
    fn named(&self, chunk: &str) -> Vec<u8> {
        const MAX_SIZE_BYTES: usize = 10;
        let (head, tail) = (&self.code[..self.name.start], &self.code[self.name.end..]);
        let mut code = Vec::with_capacity(head.len() + chunk.len() + MAX_SIZE_BYTES + tail.len());
        code.extend_from_slice(head);
        // `ldump.c`'s `dumpSize` of the string's length plus one: 7 bits a byte, the most significant
        // first, the last byte marked with 0x80.
        let size = chunk.len() + 1;
        let bytes = (usize::BITS - size.leading_zeros()).div_ceil(7).max(1);
        for i in (0..bytes).rev() {
            let bits = u8::try_from((size >> (7 * i)) & 0x7f).unwrap_or_default();
            code.push(if i == 0 { bits | 0x80 } else { bits });
        }
        code.extend_from_slice(chunk.as_bytes());
        code.extend_from_slice(tail);
        code
    }
}

/// Every embedded file as (path under `runtime/lua/`, source, bytecode), sorted by path.
static FILES: &[(&str, &str, Option<Bytecode>)] = include!(concat!(env!("OUT_DIR"), "/runtime_lua.rs"));

fn entry(path: &str) -> Option<&'static (&'static str, &'static str, Option<Bytecode>)> {
    FILES
        .binary_search_by(|(name, ..)| (*name).cmp(path))
        .ok()
        .map(|i| &FILES[i])
}

pub fn source(path: &str) -> Option<&'static str> {
    entry(path).map(|(_, source, _)| *source)
}

pub fn files() -> impl Iterator<Item = (&'static str, &'static str)> {
    FILES.iter().map(|(name, source, _)| (*name, *source))
}

pub fn load(lua: &Lua, path: &str, chunk: &str) -> Option<mlua::Result<Function>> {
    let (_, source, bytecode) = entry(path)?;
    Some(load_from(lua, path, source, bytecode.as_ref(), chunk))
}

fn load_from(
    lua: &Lua,
    path: &str,
    source: &str,
    bytecode: Option<&Bytecode>,
    chunk: &str,
) -> mlua::Result<Function> {
    let undumped = bytecode.and_then(|bytecode| {
        lua.load(bytecode.named(chunk))
            .set_name(chunk)
            .set_mode(ChunkMode::Binary)
            .into_function()
            .inspect_err(|err| tracing::debug!(target: "ned_lua", "{path}: compiling the source: {err}"))
            .ok()
    });
    undumped.map_or_else(
        || {
            lua.load(source)
                .set_name(chunk)
                .set_mode(ChunkMode::Text)
                .into_function()
        },
        Ok,
    )
}

#[doc(hidden)]
pub fn has_bytecode(path: &str) -> bool {
    entry(path).is_some_and(|(_, _, bytecode)| bytecode.is_some())
}

fn origin_file(ed: &Editor, file: &str) -> Option<OriginFile> {
    let shipped = format!("ned/{file}");
    if let Some(text) = source(&shipped) {
        return Some(OriginFile::Shipped {
            path: Arc::from(shipped),
            text,
        });
    }
    let dir = crate::unit::config_dir(ed).unwrap_or_default();
    Some(OriginFile::Disk(resolve_path(&dir, Path::new(file))))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    keymap::source::set_origin_files(reg, origin_file);
    Ok(())
}

#[cfg(all(test, feature = "lua54"))]
mod tests {
    use super::*;

    #[test]
    fn the_bytecode_is_the_compiled_source() {
        let lua = Lua::new();
        for (path, source) in files() {
            assert!(has_bytecode(path), "{path} has no bytecode");
            let (_, _, Some(bytecode)) = entry(path).expect("embedded") else {
                panic!("{path} has no bytecode");
            };
            for chunk in [
                format!("@{path}"),
                "@keys edit".to_owned(),
                format!("@{}", "x".repeat(300)),
            ] {
                let compiled = lua
                    .load(source)
                    .set_name(chunk.as_str())
                    .set_mode(ChunkMode::Text)
                    .into_function()
                    .unwrap_or_else(|err| panic!("{path}: {err}"));
                // The bytecode itself must load: `load` would quietly
                // compile the source if it did not.
                let undumped = lua
                    .load(bytecode.named(&chunk))
                    .set_mode(ChunkMode::Binary)
                    .into_function()
                    .unwrap_or_else(|err| panic!("{path} as {chunk}: the bytecode does not load: {err}"));
                assert!(undumped.dump(false) == compiled.dump(false), "{path} as {chunk}");
                let loaded = load(&lua, path, &chunk)
                    .expect("embedded")
                    .unwrap_or_else(|err| panic!("{path}: {err}"));
                assert!(loaded.dump(false) == compiled.dump(false), "{path} as {chunk}");
                assert_eq!(loaded.info().source.as_deref(), Some(chunk.as_str()));
            }
        }
        assert!(load(&lua, "ned/nothing.lua", "@x").is_none());
    }

    #[test]
    fn a_dump_that_does_not_load_compiles_the_source() {
        static CODE: &[u8] = b"\x1bLua\x99 not a dump";
        let lua = Lua::new();
        let bytecode = Bytecode {
            code: CODE,
            name: 5..6,
        };
        let source = "local x = 1\nreturn x + 1";
        let f = load_from(&lua, "x.lua", source, Some(&bytecode), "@x.lua").expect("compiles");
        assert_eq!(f.call::<i64>(()).expect("runs"), 2);
        let err = load_from(&lua, "x.lua", "return +", Some(&bytecode), "@x.lua").expect_err("no syntax");
        assert!(matches!(err, mlua::Error::SyntaxError { .. }), "{err}");
        assert!(err.to_string().contains("x.lua:1:"), "{err}");
        let (_, _, Some(shipped)) = entry("ned/prelude.lua").expect("embedded") else {
            panic!("the prelude has bytecode");
        };
        // The size of a long name takes more than one byte.
        let long = format!("@{}", "y".repeat(200));
        let named = shipped.named(&long);
        let f = lua
            .load(named)
            .set_mode(ChunkMode::Binary)
            .into_function()
            .expect("undumps");
        assert_eq!(f.info().source.as_deref(), Some(long.as_str()));
    }
}
