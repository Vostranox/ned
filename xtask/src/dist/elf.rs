// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Check stripped 64-bit little-endian ELF files using System V gABI offsets.
//! Loading needs `SHT_DYNSYM`. Only `SHT_SYMTAB` indicates an unstripped binary.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, ensure};

const SHT_SYMTAB: u32 = 2;

/// The ELF identification: magic, 64-bit class, little-endian data.
const IDENT: [u8; 6] = [0x7f, b'E', b'L', b'F', 2, 1];

const HEADER_LEN: usize = 64;

pub fn has_symbol_table(path: &Path) -> Result<bool> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut header = [0; HEADER_LEN];
    file.read_exact(&mut header)
        .with_context(|| format!("{} is too short for an ELF file", path.display()))?;
    ensure!(
        header[..IDENT.len()] == IDENT,
        "{} is not a 64-bit little-endian ELF file",
        path.display()
    );
    let table = Table {
        offset: u64_at(&header, 0x28),
        entry_len: usize::from(u16_at(&header, 0x3a)),
    };
    if table.offset == 0 {
        return Ok(false);
    }
    ensure!(
        table.entry_len >= 0x28,
        "{}: malformed section headers",
        path.display()
    );
    let mut entry = vec![0; table.entry_len];
    let mut count = u64::from(u16_at(&header, 0x3c));
    if count == 0 {
        // Extended numbering: the count lives in the first header's `sh_size`.
        table.read(&mut file, 0, &mut entry, path)?;
        count = u64_at(&entry, 0x20);
    }
    for index in 0..count {
        table.read(&mut file, index, &mut entry, path)?;
        if u32_at(&entry, 4) == SHT_SYMTAB {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Table {
    offset: u64,
    entry_len: usize,
}

impl Table {
    fn read(&self, file: &mut File, index: u64, entry: &mut [u8], path: &Path) -> Result<()> {
        let at = index
            .checked_mul(self.entry_len as u64)
            .and_then(|delta| self.offset.checked_add(delta))
            .with_context(|| format!("{}: malformed section headers", path.display()))?;
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(entry)
            .with_context(|| format!("{}: truncated section headers", path.display()))
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::fixtures::fake_elf;
    use crate::testdir::TestDir;

    #[test]
    fn a_symbol_table_marks_an_unstripped_binary() {
        let dir = TestDir::new("dist-elf");
        let stripped = dir.path().join("stripped");
        let unstripped = dir.path().join("unstripped");
        let bare = dir.path().join("bare");
        std::fs::write(&stripped, fake_elf(&[0, 1, 11, 3])).unwrap();
        std::fs::write(&unstripped, fake_elf(&[0, 1, 11, SHT_SYMTAB, 3])).unwrap();
        std::fs::write(&bare, fake_elf(&[])).unwrap();
        assert!(!has_symbol_table(&stripped).unwrap());
        assert!(has_symbol_table(&unstripped).unwrap());
        assert!(!has_symbol_table(&bare).unwrap());
    }
}
