// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test thread reads and writes the stub directory, not the core"
)]

use std::fs;
use std::path::PathBuf;

use ned_app::headless::{Harness, HarnessOpts};
use ned_lua::stubs::{self, FILES, Generated};

fn meta_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../runtime/lua/meta")
}

fn generate() -> Generated {
    let mut h = Harness::new(HarnessOpts::default()).expect("the harness starts");
    // Resolve `\[command]` references with the default key scheme.
    h.run(
        "scheme",
        |core| async move { ned_lua::unit::run_scheme(&core, false) },
    );
    h.core()
        .read(|r| {
            let commands = &r.editor().reg.commands;
            for &name in ned_core::help::CATALOGUE {
                let def = commands.id(name).and_then(|id| commands.get(id));
                assert!(
                    def.is_some_and(|d| !d.flags.contains(ned_core::CmdFlags::PLACEHOLDER)),
                    "missing implementation for {name} in the command catalogue"
                );
            }
        })
        .expect("the registry is available");
    stubs::generate(h.core()).expect("the stubs generate")
}

#[test]
fn the_stubs_describe_the_api_and_the_registries() {
    let generated = generate();
    assert_eq!(generated.files.iter().map(|f| f.name).collect::<Vec<_>>(), FILES);
    if !generated.undocumented.is_empty() {
        println!(
            "functions the stub catalogue does not describe yet: {}",
            generated.undocumented.join(", ")
        );
    }
    sync(&generated);
}

fn sync(generated: &Generated) {
    let dir = meta_dir();
    let bless = std::env::var_os("NED_BLESS").is_some();
    let check = std::env::var_os("NED_STUBS_CHECK").is_some();
    if bless && !check {
        fs::create_dir_all(&dir).expect("the stub directory can be made");
        for file in &generated.files {
            fs::write(dir.join(file.name), &file.text).expect("a stub file can be written");
        }
        println!(
            "stubs: wrote {} files into {}",
            generated.files.len(),
            dir.display()
        );
    } else if check {
        let stale: Vec<&str> = generated
            .files
            .iter()
            .filter(|file| fs::read_to_string(dir.join(file.name)).ok().as_deref() != Some(&file.text))
            .map(|file| file.name)
            .collect();
        assert!(
            stale.is_empty(),
            "stale LuaLS stubs in {}: {} (run `cargo xtask stubs`)",
            dir.display(),
            stale.join(", ")
        );
    }
}
