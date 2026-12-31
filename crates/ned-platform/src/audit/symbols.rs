// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve stack addresses from mapped ELF files on the reader's thread, outside the supervisor.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::demangle::demangle;

pub(super) struct Symbols {
    maps: Vec<Mapping>,
    objects: HashMap<PathBuf, Option<Object>>,
}

impl Symbols {
    pub(super) fn of_this_process() -> Symbols {
        let maps = std::fs::read_to_string("/proc/self/maps")
            .map(|maps| maps.lines().filter_map(Mapping::parse).collect())
            .unwrap_or_default();
        Symbols {
            maps,
            objects: HashMap::new(),
        }
    }

    pub(super) fn describe(&mut self, frames: &[usize]) -> String {
        let mut out = String::new();
        for (i, at) in frames.iter().enumerate() {
            let _ = writeln!(out, "{i:>4}: {}", self.name(*at));
        }
        out
    }

    fn name(&mut self, at: usize) -> String {
        let Some(map) = self.maps.iter().find(|map| (map.start..map.end).contains(&at)) else {
            return format!("{at:#x}");
        };
        let offset = map.offset + (at - map.start) as u64;
        let object = self
            .objects
            .entry(map.path.clone())
            .or_insert_with(|| Object::read(&map.path).ok());
        match object.as_ref().and_then(|object| object.function_at(offset)) {
            Some(symbol) => demangle(symbol),
            None => format!("{}+{offset:#x}", map.path.display()),
        }
    }
}

struct Mapping {
    start: usize,
    end: usize,
    offset: u64,
    path: PathBuf,
}

impl Mapping {
    /// `/proc/self/maps` has five fields before the path, which can contain spaces.
    fn parse(line: &str) -> Option<Mapping> {
        let mut fields = line.splitn(6, ' ');
        let (range, perms, offset) = (fields.next()?, fields.next()?, fields.next()?);
        let path = fields.nth(2)?.trim_start();
        if perms.as_bytes().get(2) != Some(&b'x') || !path.starts_with('/') {
            return None;
        }
        let (start, end) = range.split_once('-')?;
        Some(Mapping {
            start: usize::from_str_radix(start, 16).ok()?,
            end: usize::from_str_radix(end, 16).ok()?,
            offset: u64::from_str_radix(offset, 16).ok()?,
            path: PathBuf::from(path),
        })
    }
}

struct Object {
    /// The loaded segments: file offset, size in the file, virtual address.
    loads: Vec<(u64, u64, u64)>,
    /// The functions, by start address: start, end, name in `names`.
    functions: Vec<(u64, u64, usize)>,
    names: Vec<u8>,
}

const PT_LOAD: u64 = 1;
const SHT_SYMTAB: u64 = 2;
const SHT_DYNSYM: u64 = 11;
const STT_FUNC: u8 = 2;
const SYMBOL_SIZE: usize = 24;

impl Object {
    fn read(path: &Path) -> io::Result<Object> {
        let file = File::open(path)?;
        let header = read_at(&file, 0, 64)?;
        if !header.starts_with(b"\x7fELF\x02\x01") {
            return Err(io::Error::other("not a 64-bit little-endian ELF file"));
        }
        let loads = table(&file, &header, 0x20, 0x36)?
            .iter()
            .filter(|segment| int(segment, 0, 4) == PT_LOAD)
            .map(|segment| (int(segment, 8, 8), int(segment, 32, 8), int(segment, 16, 8)))
            .collect();
        let sections = table(&file, &header, 0x28, 0x3a)?;
        let symbols = [SHT_SYMTAB, SHT_DYNSYM]
            .iter()
            .find_map(|kind| sections.iter().find(|section| int(section, 4, 4) == *kind))
            .ok_or_else(|| io::Error::other("no symbol table"))?;
        let strings = usize::try_from(int(symbols, 40, 4))
            .ok()
            .and_then(|index| sections.get(index))
            .ok_or_else(|| io::Error::other("no string table"))?;
        let names = read_at(&file, int(strings, 24, 8), int(strings, 32, 8))?;
        let mut functions: Vec<(u64, u64, usize)> = read_at(&file, int(symbols, 24, 8), int(symbols, 32, 8))?
            .as_chunks::<SYMBOL_SIZE>()
            .0
            .iter()
            .filter(|symbol| symbol[4] & 0xf == STT_FUNC && int(*symbol, 16, 8) > 0)
            .filter_map(|symbol| {
                let start = int(symbol, 8, 8);
                let name = usize::try_from(int(symbol, 0, 4)).ok()?;
                Some((start, start.checked_add(int(symbol, 16, 8))?, name))
            })
            .collect();
        functions.sort_unstable();
        Ok(Object {
            loads,
            functions,
            names,
        })
    }

    fn function_at(&self, offset: u64) -> Option<&str> {
        let (file_start, _, address_start) = self
            .loads
            .iter()
            .find(|(start, size, _)| (*start..start.saturating_add(*size)).contains(&offset))?;
        let address = offset - file_start + address_start;
        let after = self.functions.partition_point(|(start, ..)| *start <= address);
        let (_, _, name) = self.functions[..after]
            .iter()
            .rev()
            .find(|(_, end, _)| address < *end)?;
        let name = self.names.get(*name..)?;
        let len = name.iter().position(|b| *b == 0)?;
        std::str::from_utf8(&name[..len]).ok()
    }
}

/// The entries of the program (`offset` 0x20) or section (0x28) header table, whose entry size and
/// count follow at `size` and `size + 2`.
fn table(file: &File, header: &[u8], offset: usize, size: usize) -> io::Result<Vec<Vec<u8>>> {
    let entry = int(header, size, 2);
    let entries = read_at(file, int(header, offset, 8), entry * int(header, size + 2, 2))?;
    let entry = usize::try_from(entry).map_err(io::Error::other)?.max(1);
    Ok(entries.chunks_exact(entry).map(<[u8]>::to_vec).collect())
}

/// Cap reads at 1 GiB, well above the size of ned's symbol tables.
fn read_at(file: &File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let len = usize::try_from(len)
        .ok()
        .filter(|len| *len <= 1 << 30)
        .ok_or_else(|| io::Error::other("an ELF table larger than 1 GiB"))?;
    let mut bytes = vec![0; len];
    file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes)
}

fn int(bytes: &[u8], at: usize, len: usize) -> u64 {
    bytes.get(at..at + len).map_or(0, |field| {
        field.iter().rev().fold(0, |n, byte| n << 8 | u64::from(*byte))
    })
}
