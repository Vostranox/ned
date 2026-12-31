// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read PE32+ headers and resources for the Windows zip check (Microsoft's "PE Format").

use anyhow::{Context, Result, ensure};

use super::u32_at;

pub const AMD64: u16 = 0x8664;
pub const ARM64: u16 = 0xaa64;

pub const GUI: u16 = 2;
pub const CONSOLE: u16 = 3;

/// Explorer uses the icon group, which lists the individual icon images.
const RT_GROUP_ICON: u32 = 14;

const PE32_PLUS: u16 = 0x20b;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub machine: u16,
    pub subsystem: u16,
    pub imports: Vec<String>,
    pub icon: bool,
}

impl Program {
    pub fn c_runtime_imports(&self) -> Vec<&str> {
        self.imports
            .iter()
            .map(String::as_str)
            .filter(|dll| is_c_runtime(dll))
            .collect()
    }
}

pub fn is_c_runtime(dll: &str) -> bool {
    let dll = dll.to_ascii_lowercase();
    [
        "vcruntime",
        "msvcp",
        "msvcr",
        "ucrtbase",
        "api-ms-win-crt-",
        "concrt",
        "vcomp",
    ]
    .iter()
    .any(|prefix| dll.starts_with(prefix))
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    let slice = bytes.get(at..at + 2).context("the file ends early")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

struct Section {
    address: u32,
    size: u32,
    offset: u32,
}

/// A relative virtual address refers to the loaded image. Its file offset depends on the section.
fn offset_of(sections: &[Section], rva: u32) -> Result<usize> {
    let section = sections
        .iter()
        .find(|s| rva >= s.address && rva - s.address < s.size)
        .with_context(|| format!("no section holds the address {rva:#x}"))?;
    let offset = (rva - section.address)
        .checked_add(section.offset)
        .with_context(|| format!("the address {rva:#x} lies past the end of a file"))?;
    Ok(offset as usize)
}

pub fn read(bytes: &[u8]) -> Result<Program> {
    ensure!(bytes.starts_with(b"MZ"), "not a Windows program (no MZ header)");
    let pe = u32_at(bytes, 0x3c)? as usize;
    ensure!(bytes.get(pe..pe + 4) == Some(b"PE\0\0"), "no PE signature");
    let coff = pe + 4;
    let machine = u16_at(bytes, coff)?;
    let count = usize::from(u16_at(bytes, coff + 2)?);
    let optional_len = usize::from(u16_at(bytes, coff + 16)?);
    let optional = coff + 20;
    ensure!(
        u16_at(bytes, optional)? == PE32_PLUS,
        "not a 64-bit (PE32+) program"
    );
    let subsystem = u16_at(bytes, optional + 68)?;
    let directories = u32_at(bytes, optional + 108)?;
    let mut sections = Vec::with_capacity(count);
    for index in 0..count {
        let at = optional + optional_len + index * 40;
        sections.push(Section {
            size: u32_at(bytes, at + 8)?.max(u32_at(bytes, at + 16)?),
            address: u32_at(bytes, at + 12)?,
            offset: u32_at(bytes, at + 20)?,
        });
    }
    let mut imports = Vec::new();
    // Data directory 1: the import table, an array of 20-byte descriptors ending in a zero one.
    let import_rva = if directories > 1 {
        u32_at(bytes, optional + 112 + 8)?
    } else {
        0
    };
    if import_rva != 0 {
        let mut at = offset_of(&sections, import_rva)?;
        loop {
            let descriptor = bytes.get(at..at + 20).context("the import table ends early")?;
            if descriptor.iter().all(|&b| b == 0) {
                break;
            }
            let name = offset_of(&sections, u32_at(bytes, at + 12)?)?;
            let end = bytes
                .get(name..)
                .context("an import's name lies past the end of the file")?
                .iter()
                .position(|&b| b == 0)
                .context("an import's name runs off the file")?;
            imports.push(String::from_utf8_lossy(&bytes[name..name + end]).into_owned());
            at += 20;
        }
    }
    // Resource directory entries with names precede those with numeric IDs.
    let resource_rva = if directories > 2 {
        u32_at(bytes, optional + 112 + 16)?
    } else {
        0
    };
    let mut icon = false;
    if resource_rva != 0 {
        let root = offset_of(&sections, resource_rva)?;
        let named = usize::from(u16_at(bytes, root + 12)?);
        let ids = usize::from(u16_at(bytes, root + 14)?);
        for index in named..named + ids {
            icon |= u32_at(bytes, root + 16 + index * 8)? == RT_GROUP_ICON;
        }
    }
    Ok(Program {
        machine,
        subsystem,
        imports,
        icon,
    })
}

pub fn machine_of(arch: &str) -> Option<u16> {
    match arch {
        "x86_64" => Some(AMD64),
        "aarch64" => Some(ARM64),
        _ => None,
    }
}

#[cfg(test)]
pub fn fake(machine: u16, subsystem: u16, imports: &[&str]) -> Vec<u8> {
    const PE: usize = 0x80;
    const OPTIONAL_LEN: usize = 240;
    const SECTION_RVA: u32 = 0x1000;
    let headers = PE + 4 + 20 + OPTIONAL_LEN + 40;
    let raw = headers.next_multiple_of(0x200);
    let mut body = vec![0u8; 20 * (imports.len() + 1)];
    for (index, dll) in imports.iter().enumerate() {
        let name = SECTION_RVA + u32::try_from(body.len()).unwrap();
        body[index * 20 + 12..index * 20 + 16].copy_from_slice(&name.to_le_bytes());
        body.extend(dll.as_bytes());
        body.push(0);
    }
    // The resource root: one entry with an id, `RT_GROUP_ICON` (its subdirectory is not read).
    body.resize(body.len().next_multiple_of(4), 0);
    let resources = SECTION_RVA + u32::try_from(body.len()).unwrap();
    let mut root = vec![0u8; 16];
    root[14..16].copy_from_slice(&1u16.to_le_bytes());
    root.extend(RT_GROUP_ICON.to_le_bytes());
    root.extend(0x8000_0018u32.to_le_bytes());
    body.extend(root);
    let mut bytes = vec![0u8; raw];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&u32::try_from(PE).unwrap().to_le_bytes());
    bytes[PE..PE + 4].copy_from_slice(b"PE\0\0");
    let coff = PE + 4;
    bytes[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
    bytes[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes());
    bytes[coff + 16..coff + 18].copy_from_slice(&u16::try_from(OPTIONAL_LEN).unwrap().to_le_bytes());
    let optional = coff + 20;
    bytes[optional..optional + 2].copy_from_slice(&PE32_PLUS.to_le_bytes());
    bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
    bytes[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
    if !imports.is_empty() {
        bytes[optional + 120..optional + 124].copy_from_slice(&SECTION_RVA.to_le_bytes());
    }
    bytes[optional + 128..optional + 132].copy_from_slice(&resources.to_le_bytes());
    let section = optional + OPTIONAL_LEN;
    let len = u32::try_from(body.len()).unwrap();
    bytes[section + 8..section + 12].copy_from_slice(&len.to_le_bytes());
    bytes[section + 12..section + 16].copy_from_slice(&SECTION_RVA.to_le_bytes());
    bytes[section + 16..section + 20].copy_from_slice(&len.to_le_bytes());
    bytes[section + 20..section + 24].copy_from_slice(&u32::try_from(raw).unwrap().to_le_bytes());
    bytes.extend(body);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_past_the_end_are_errors() {
        let section: usize = 0x80 + 4 + 20 + 240;
        let raw = (section + 40).next_multiple_of(0x200);
        let mut bytes = fake(AMD64, GUI, &["KERNEL32.dll"]);
        bytes[section + 8..section + 12].copy_from_slice(&0x10_0000u32.to_le_bytes());
        bytes[raw + 12..raw + 16].copy_from_slice(&0x8_1000u32.to_le_bytes());
        assert!(read(&bytes).is_err());
        let mut bytes = fake(AMD64, GUI, &["KERNEL32.dll"]);
        bytes[section + 20..section + 24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn the_import_table_names_the_dlls() {
        let program = read(&fake(
            AMD64,
            GUI,
            &["KERNEL32.dll", "VCRUNTIME140.dll", "user32.dll"],
        ))
        .unwrap();
        assert_eq!(program.machine, AMD64);
        assert_eq!(program.subsystem, GUI);
        assert_eq!(
            program.imports,
            ["KERNEL32.dll", "VCRUNTIME140.dll", "user32.dll"]
        );
        assert_eq!(program.c_runtime_imports(), ["VCRUNTIME140.dll"]);
        assert!(program.icon);
        let program = read(&fake(ARM64, CONSOLE, &[])).unwrap();
        assert_eq!((program.machine, program.subsystem), (ARM64, CONSOLE));
        assert!(program.imports.is_empty());
        let optional = 0x80 + 4 + 20;
        let mut bytes = fake(AMD64, GUI, &[]);
        bytes[optional + 128..optional + 132].fill(0);
        assert!(!read(&bytes).unwrap().icon);
        let mut bytes = fake(AMD64, GUI, &[]);
        let root = read_root(&bytes);
        bytes[root + 16] = 24;
        assert!(!read(&bytes).unwrap().icon);
    }

    /// The fake section's raw data starts at 0x200.
    fn read_root(bytes: &[u8]) -> usize {
        let optional = 0x80 + 4 + 20;
        u32_at(bytes, optional + 128).unwrap() as usize - 0x1000 + 0x200
    }
}
