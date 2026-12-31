// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeSet;

use super::*;

#[cfg(unix)]
use crate::testdir::TestDir;

const VERBOSE: &str = "rustc 1.99.0 (b940084d7 2026-09-28)\nbinary: rustc\n\
                       commit-hash: b940084d7eb6a299eb4bfeb8e34901bc051e7ac4\ncommit-date: 2026-09-28\n\
                       host: x86_64-unknown-linux-gnu\nrelease: 1.99.0\nLLVM version: 23.1.1\n";

fn rustc() -> Rustc {
    Rustc::parse(VERBOSE, Path::new("/toolchain")).unwrap()
}

const MANIFEST: &str = r#"
manifest-version = "2"
[pkg.cargo]
version = "0.100.0 (5f94df478 2026-08-27)"
[pkg.rust-std]
version = "1.99.0 (b940084d7 2026-09-28)"
[pkg.rust-std.target.aarch64-apple-darwin]
available = true
url = "https://static.rust-lang.org/dist/2026-10-01/rust-std-1.99.0-aarch64-apple-darwin.tar.gz"
hash = "00"
xz_url = "https://static.rust-lang.org/dist/2026-10-01/rust-std-1.99.0-aarch64-apple-darwin.tar.xz"
xz_hash = "a7c6de8a"
[pkg.rust-std.target.i686-unknown-haiku]
available = false
"#;

#[test]
fn the_manifest_names_each_standard_library() {
    let channel = Channel::parse(MANIFEST, &rustc()).unwrap();
    let (url, hash) = channel.rust_std("aarch64-apple-darwin").unwrap();
    assert!(url.ends_with("/rust-std-1.99.0-aarch64-apple-darwin.tar.xz"));
    assert_eq!(hash, "a7c6de8a");
    assert!(channel.rust_std("i686-unknown-haiku").is_err(), "unavailable");
    assert!(channel.rust_std("x86_64-pc-windows-msvc").is_err(), "absent");
    let other = MANIFEST.replace("b940084d7 2026", "0123abcd9 2026");
    let err = format!("{:#}", Channel::parse(&other, &rustc()).unwrap_err());
    assert!(err.contains("not the running rustc"), "{err}");
}

#[cfg(unix)]
fn std_archive(dir: &TestDir, into: &Path, triple: &str) -> PathBuf {
    let staging = dir.path().join("staging");
    let rlib = format!("rust-std-1.99.0-{triple}/rust-std-{triple}/lib/rustlib/{triple}/lib/libcore.rlib");
    dir.write(&staging.join(&rlib), "rlib");
    fs::create_dir_all(into).unwrap();
    let archive = into.join(format!("rust-std-1.99.0-{triple}.tar.xz"));
    cmd::run(
        Command::new("tar")
            .arg("-cJf")
            .arg(&archive)
            .arg("-C")
            .arg(&staging)
            .arg(format!("rust-std-1.99.0-{triple}")),
    )
    .unwrap();
    archive
}

#[cfg(unix)]
#[test]
fn a_standard_library_is_checked_unpacked_and_marked() {
    let dir = TestDir::new("check-targets-unpack");
    let cache = CrossCache::new(dir.path().join("cross"), &rustc());
    let triple = "x86_64-pc-windows-gnu";
    let archive = std_archive(&dir, &cache.dir.join("tmp").join(triple), triple);
    let hash = sha256(&archive).unwrap();

    let wrong = cache.unpack(triple, &archive, "00").unwrap_err();
    assert!(format!("{wrong:#}").contains("the channel manifest says 00"));
    assert!(!cache.marker(triple).exists());

    cache.unpack(triple, &archive, &hash).unwrap();
    assert!(cache.rustlib(triple).join("lib/libcore.rlib").is_file());
    assert_eq!(fs::read_to_string(cache.marker(triple)).unwrap(), hash);
}

fn member(name: &str, kind: &str, minos: Option<&str>) -> vt::Member {
    vt::Member {
        name: name.to_owned(),
        kind: Some(kind.to_owned()),
        minos: minos.map(str::to_owned),
    }
}

#[test]
fn every_function_ned_vt_sys_binds_must_be_defined() {
    let bindings = "unsafe extern \"C\" {\n    pub fn ghostty_type_json() -> *const c_char;\n}\n\
                    pub struct GhosttyAllocator;\n\
                    unsafe extern \"C\" {\n    pub fn ghostty_free(a: *const GhosttyAllocator, len: usize);\n}\n";
    let bound = vt::bound_functions(bindings);
    assert_eq!(
        bound.iter().copied().collect::<Vec<_>>(),
        ["ghostty_free", "ghostty_type_json"]
    );
    let nm = "\nbase64.o:\n_ghostty_simd_base64_decode\n_ghostty_type_json\n\nvt.o:\n_memcpy\n";
    let exports = vt::exports(nm, "_");
    assert_eq!(
        exports.iter().copied().collect::<Vec<_>>(),
        ["ghostty_simd_base64_decode", "ghostty_type_json"]
    );
    let coff = vt::Objects::Coff {
        format: "coff-x86-64",
    };
    let members = [member("vt.obj", "coff-x86-64", None)];
    assert_eq!(
        vt::problems(&coff, &bound, &exports, &members),
        ["1 of the 2 functions ned-vt-sys binds is not defined: ghostty_free"]
    );
    assert!(
        vt::problems(
            &coff,
            &bound,
            &vt::exports("ghostty_free\nghostty_type_json\n", ""),
            &members
        )
        .is_empty()
    );
}

/// Abridged `llvm-objdump --macho --private-headers` output.
const MACHO_HEADERS: &str = "Archive : /t/libghostty-vt.a
/t/libghostty-vt.a(base64.o):
Mach header
      magic cputype cpusubtype  caps    filetype ncmds sizeofcmds      flags
MH_MAGIC_64   ARM64        ALL  0x00      OBJECT     4       1160 SUBSECTIONS_VIA_SYMBOLS
Load command 0
      cmd LC_SEGMENT_64
  cmdsize 712
Load command 1
       cmd LC_BUILD_VERSION
   cmdsize 32
  platform macos
       sdk n/a
     minos 13.0
    ntools 1
     tool LD
  version 1022.1
/t/libghostty-vt.a(old.o):
Mach header
      magic cputype cpusubtype  caps    filetype ncmds sizeofcmds      flags
MH_MAGIC_64  X86_64        ALL  0x00      OBJECT     1         16 SUBSECTIONS_VIA_SYMBOLS
Load command 0
      cmd LC_VERSION_MIN_MACOSX
  cmdsize 16
  version 14.2
      sdk n/a
/t/libghostty-vt.a(bare.o):
Mach header
      magic cputype cpusubtype  caps    filetype ncmds sizeofcmds      flags
MH_MAGIC_64   ARM64        ALL  0x00      OBJECT     0          0 SUBSECTIONS_VIA_SYMBOLS
";

#[test]
fn macho_objects_must_be_for_the_targets_cpu_and_its_oldest_macos() {
    let mac = vt::Objects::MachO {
        cpu: "ARM64",
        minos: "13.0",
    };
    let members = mac.members(MACHO_HEADERS);
    assert_eq!(
        members,
        [
            member("base64.o", "ARM64", Some("13.0")),
            member("old.o", "X86_64", Some("14.2")),
            member("bare.o", "ARM64", None),
        ]
    );
    let none = BTreeSet::new();
    assert_eq!(
        vt::problems(&mac, &none, &none, &members),
        [
            "old.o: Mach-O X86_64, not Mach-O ARM64",
            "old.o: needs macOS 14.2, newer than 13.0",
            "bare.o: names no oldest macOS (LC_BUILD_VERSION)",
        ]
    );
    assert!(vt::problems(&mac, &none, &none, &members[..1]).is_empty());
    assert_eq!(
        vt::problems(&mac, &none, &none, &[]),
        ["llvm-objdump found no object in the archive"]
    );
    assert!(vt::newer("13.0.1", "13.0") && vt::newer("14", "13.0"));
    assert!(!vt::newer("13", "13.0") && !vt::newer("12.3", "13.0"));
}

/// Abridged `llvm-objdump --file-headers` output. Zig names members by build path.
const COFF_HEADERS: &str = "
/t/ghostty-vt-static.lib(/t/zig-local-cache/o/321a/base64.obj):\tfile format coff-x86-64
architecture: x86_64
start address: 0x0000000000000000

/t/ghostty-vt-static.lib(C:\\z\\vt.obj):\tfile format coff-arm64
architecture: aarch64
start address: 0x0000000000000000
";

#[test]
fn coff_objects_must_be_of_the_targets_format() {
    let coff = vt::Objects::Coff {
        format: "coff-x86-64",
    };
    let members = coff.members(COFF_HEADERS);
    assert_eq!(
        members,
        [
            member("base64.obj", "coff-x86-64", None),
            member("vt.obj", "coff-arm64", None)
        ]
    );
    let none = BTreeSet::new();
    assert_eq!(
        vt::problems(&coff, &none, &none, &members),
        ["vt.obj: coff-arm64, not coff-x86-64"]
    );
}
