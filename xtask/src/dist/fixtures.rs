// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use super::layout::{DESKTOP, INSTALLER, Inputs};
use crate::repo::Repo;
use crate::testdir::TestDir;

/// Section type 2 is a symbol table for the stripped check.
pub fn fake_elf(sections: &[u32]) -> Vec<u8> {
    const HEADER: usize = 64;
    const SECTION: u16 = 64;
    let mut bytes = vec![0; HEADER];
    bytes[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    if !sections.is_empty() {
        bytes[0x28..0x30].copy_from_slice(&(HEADER as u64).to_le_bytes());
    }
    bytes[0x3a..0x3c].copy_from_slice(&SECTION.to_le_bytes());
    let count = u16::try_from(sections.len()).unwrap();
    bytes[0x3c..0x3e].copy_from_slice(&count.to_le_bytes());
    for kind in sections {
        let mut header = vec![0; usize::from(SECTION)];
        header[4..8].copy_from_slice(&kind.to_le_bytes());
        bytes.extend(header);
    }
    bytes
}

pub fn fake_inputs(dir: &TestDir) -> Inputs {
    let root = dir.path().join("repo");
    dir.write(&root.join("LICENSE"), "GNU GENERAL PUBLIC LICENSE\n");
    dir.write(
        &root.join("docs/legal/LICENSES/GPL-3.0-or-later.txt"),
        "GPL-3.0-or-later\n",
    );
    dir.write(&root.join("docs/legal/LICENSES/MIT.txt"), "MIT\n");
    let repo = Repo::locate().unwrap();
    for path in [DESKTOP, INSTALLER] {
        let entry = std::fs::read_to_string(repo.path(path)).unwrap();
        dir.write(&root.join(path), &entry);
    }
    for name in ["keys", "modal", "moving", "my-scheme"] {
        let path = format!("examples/keys/{name}.lua");
        let source = std::fs::read_to_string(repo.path(&path)).unwrap();
        dir.write(&root.join(path), &source);
    }
    dir.write(&root.join("examples/feature-rust/Cargo.toml"), "[package]\n");
    for agent in ["claude", "codex"] {
        for name in ["package.json", "package-lock.json"] {
            dir.write(&root.join("runtime/agents/adapters").join(agent).join(name), "{}");
        }
    }
    let grammars = root.join("vendor/grammars");
    dir.write(&grammars.join("c/PROVENANCE.toml"), "link = \"static\"\n");
    dir.write(&grammars.join("c/src/parser.c"), "/* the static core's */\n");
    dir.write(
        &grammars.join("regex/PROVENANCE.toml"),
        "link = \"dynamic\"\n[sha256]\nLICENSE = \"licence\"\n\"src/parser.c\" = \"parser\"\n",
    );
    dir.write(&grammars.join("regex/LICENSE"), "MIT\n");
    dir.write(&grammars.join("regex/src/parser.c"), "/* built on first use */\n");
    let notices = dir.path().join("THIRD_PARTY.md");
    dir.write(&notices, "# Third-party notices\n");
    let licences = dir.path().join("THIRD_PARTY-LICENSES.md");
    dir.write(&licences, "# Licences of the third-party code in ned\n");
    let build = dir.path().join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("ned-editor"), fake_elf(&[0, 1, 11])).unwrap();
    std::fs::write(build.join("ned"), fake_elf(&[0, 1])).unwrap();
    Inputs {
        root,
        gui: build.join("ned-editor"),
        cli: build.join("ned"),
        notices,
        licences,
    }
}
