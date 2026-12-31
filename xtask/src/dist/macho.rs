// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read thin 64-bit little-endian Mach-O files using Apple's `<mach-o/loader.h>`.
//! Dependencies from Homebrew or a build tree may be missing on the user's Mac.

use anyhow::{Context, Result, bail, ensure};

use super::u32_at;

pub const X86_64: u32 = 0x0100_0007;
pub const ARM64: u32 = 0x0100_000c;

const MAGIC_64: u32 = 0xfeed_facf;
/// `FAT_MAGIC` (a universal file), as a little-endian read sees its big-endian bytes.
const FAT_MAGIC: u32 = 0xbeba_feca;

const LC_LOAD_DYLIB: u32 = 0xc;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001f;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_BUILD_VERSION: u32 = 0x32;
const LC_VERSION_MIN_MACOSX: u32 = 0x24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub cpu: u32,
    pub minos: Option<String>,
    /// Whether it has an `LC_CODE_SIGNATURE` load command.
    pub signed: bool,
    pub libraries: Vec<String>,
}

impl Program {
    pub fn foreign_libraries(&self) -> Vec<&str> {
        self.libraries
            .iter()
            .map(String::as_str)
            .filter(|path| !path.starts_with("/usr/lib/") && !path.starts_with("/System/Library/"))
            .collect()
    }
}

/// Mach-O packs versions into 16, 8 and 8 bits. Match `otool` by omitting a zero patch number.
fn version(packed: u32) -> String {
    let (major, minor, patch) = (packed >> 16, (packed >> 8) & 0xff, packed & 0xff);
    if patch == 0 {
        format!("{major}.{minor}")
    } else {
        format!("{major}.{minor}.{patch}")
    }
}

pub fn read(bytes: &[u8]) -> Result<Program> {
    let magic = u32_at(bytes, 0)?;
    if magic == FAT_MAGIC {
        bail!("a universal (fat) file, not one architecture's program");
    }
    ensure!(magic == MAGIC_64, "not a 64-bit Mach-O program");
    let cpu = u32_at(bytes, 4)?;
    let count = u32_at(bytes, 16)?;
    let mut program = Program {
        cpu,
        minos: None,
        signed: false,
        libraries: Vec::new(),
    };
    // The load commands follow the 32-byte header, each `cmd`, `cmdsize` and its body.
    let mut at = 32;
    for _ in 0..count {
        let command = u32_at(bytes, at)?;
        let size = u32_at(bytes, at + 4)? as usize;
        ensure!(size >= 8, "a load command of {size} bytes");
        let body = bytes
            .get(at..at + size)
            .context("a load command runs off the file")?;
        match command {
            LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB => {
                let name = u32_at(body, 8)? as usize;
                let text = body
                    .get(name..)
                    .context("a library's name runs off its command")?;
                let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
                program
                    .libraries
                    .push(String::from_utf8_lossy(&text[..end]).into_owned());
            }
            LC_CODE_SIGNATURE => program.signed = true,
            LC_BUILD_VERSION => program.minos = Some(version(u32_at(body, 12)?)),
            LC_VERSION_MIN_MACOSX if program.minos.is_none() => {
                program.minos = Some(version(u32_at(body, 8)?));
            }
            _ => {}
        }
        at += size;
    }
    Ok(program)
}

pub fn cpu_of(arch: &str) -> Option<u32> {
    match arch {
        "x86_64" => Some(X86_64),
        "aarch64" => Some(ARM64),
        _ => None,
    }
}

#[cfg(test)]
pub fn fake(cpu: u32, minos: (u32, u32), signed: bool, libraries: &[&str]) -> Vec<u8> {
    let mut commands = Vec::new();
    let mut count = 0u32;
    let mut push = |command: u32, body: &[u8]| {
        let size = (8 + body.len()).next_multiple_of(8);
        commands.extend(command.to_le_bytes());
        commands.extend(u32::try_from(size).unwrap().to_le_bytes());
        commands.extend(body);
        commands.resize(commands.len() + size - 8 - body.len(), 0);
        count += 1;
    };
    // platform 1 (macOS), minos, sdk 26.0, no tools.
    let build = [1, (minos.0 << 16) | (minos.1 << 8), 26 << 16, 0];
    push(LC_BUILD_VERSION, &build.map(u32::to_le_bytes).concat());
    for library in libraries {
        // name offset 24, timestamp, current and compatibility versions, then the name.
        let mut body = [24u32, 2, 0x1_0000, 0x1_0000].map(u32::to_le_bytes).concat();
        body.extend(library.as_bytes());
        body.push(0);
        push(LC_LOAD_DYLIB, &body);
    }
    if signed {
        push(LC_CODE_SIGNATURE, &[0; 8]);
    }
    // MH_EXECUTE, flags, reserved.
    let header = [
        MAGIC_64,
        cpu,
        0,
        2,
        count,
        u32::try_from(commands.len()).unwrap(),
        0x85,
        0,
    ];
    let mut bytes = header.map(u32::to_le_bytes).concat();
    bytes.extend(commands);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_tells_its_cpu_its_minimum_macos_its_signature_and_its_libraries() {
        let bytes = fake(
            ARM64,
            (13, 0),
            true,
            &[
                "/usr/lib/libSystem.B.dylib",
                "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit",
                "/opt/homebrew/lib/libzstd.1.dylib",
            ],
        );
        let program = read(&bytes).unwrap();
        assert_eq!(program.cpu, ARM64);
        assert_eq!(program.minos.as_deref(), Some("13.0"));
        assert!(program.signed);
        assert_eq!(program.libraries.len(), 3);
        assert_eq!(program.foreign_libraries(), ["/opt/homebrew/lib/libzstd.1.dylib"]);
        let unsigned = read(&fake(X86_64, (14, 2), false, &[])).unwrap();
        assert_eq!(
            (unsigned.cpu, unsigned.minos.as_deref(), unsigned.signed),
            (X86_64, Some("14.2"), false)
        );
        assert_eq!(version(0x000d_0001), "13.0.1");
    }
}
