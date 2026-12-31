// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build and check the portable Windows zip. Link the C runtime statically so users
//! can run it without the Visual C++ Redistributable.

use std::env;
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::layout::{self, Inputs, Item, Names, System};
use super::{pe, zipped};
use crate::args::Args;
use crate::repo::Repo;
use crate::report::{self, Status};

pub const README: &str = "xtask/dist/windows/README.txt";

pub const GUI: &str = "ned-editor.exe";
pub const CLI: &str = "ned.exe";

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let verify = args.flag("check");
    let tag = args.value("tag")?;
    let target = args.value("target")?;
    args.finish()?;
    let _lock = super::lock_target_dir(&repo.target_dir())?;
    let version = super::version(repo)?;
    if let Some(tag) = &tag {
        super::check_tag(tag, &version)?;
    }
    let triple = target.unwrap_or_else(|| format!("{}-pc-windows-msvc", env::consts::ARCH));
    let arch = arch_of(&triple)?;
    let notices = super::third_party(repo)?;
    let licences = repo.target_dir().join(layout::LICENCES_ENTRY);
    let licence_problems = super::notices::write(repo, &licences, Some(&triple))?;
    if !licence_problems.is_empty() {
        return Ok(report::problems("dist", &licence_problems));
    }
    let static_crt = static_crt(&triple);
    let extra = ["--target", triple.as_str(), "--config", static_crt.as_str()];
    let (gui, cli) = super::build(repo, System::Windows, &extra)?;
    let names = Names::new(&version, arch, System::Windows);
    let items = items(&Inputs {
        root: repo.root.clone(),
        gui,
        cli,
        notices,
        licences,
    })?;
    let out = repo.target_dir().join("archive");
    let archive = zipped::pack(&out, &names, &items, super::source_date_epoch()?)?;
    println!("dist: {}", archive.display());
    if !verify {
        return Ok(Status::Pass);
    }
    Ok(report::problems(
        "dist",
        &check(&out, &names, &items, arch, &version)?,
    ))
}

fn arch_of(triple: &str) -> Result<&str> {
    match triple.split_once("-pc-windows-msvc") {
        Some((arch @ ("x86_64" | "aarch64"), "")) => Ok(arch),
        _ => bail!(
            "the Windows zip builds for x86_64-pc-windows-msvc or aarch64-pc-windows-msvc, not `{triple}`"
        ),
    }
}

/// Scope `+crt-static` to the target so host build scripts and proc macros are unaffected.
fn static_crt(triple: &str) -> String {
    format!("target.{triple}.rustflags=[\"-C\", \"target-feature=+crt-static\"]")
}

pub fn items(inputs: &Inputs) -> Result<Vec<Item>> {
    let mut items = vec![
        Item::file(GUI, &inputs.gui, true),
        Item::file(CLI, &inputs.cli, true),
        Item::file("README.txt", layout::input_file(&inputs.root, README)?, false),
    ];
    layout::shared(inputs, &mut items)?;
    layout::examples(inputs, &mut items, layout::EXAMPLES)?;
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

pub fn check(out: &Path, names: &Names, items: &[Item], arch: &str, version: &str) -> Result<Vec<String>> {
    let (entries, mut problems) = zipped::read(out, names, items)?;
    let machine = pe::machine_of(arch).context("an architecture without a PE machine")?;
    for (program, subsystem) in [(GUI, pe::GUI), (CLI, pe::CONSOLE)] {
        let Some(zipped::Entry::File(content, _)) = entries.get(program) else {
            continue;
        };
        match pe::read(content) {
            Ok(read) => {
                if read.machine != machine {
                    problems.push(format!(
                        "{program} is built for machine {:#x}, not {arch}",
                        read.machine
                    ));
                }
                if read.subsystem != subsystem {
                    problems.push(format!(
                        "{program} has subsystem {}, expected {subsystem} (2 a window program, 3 a console one)",
                        read.subsystem
                    ));
                }
                if !read.icon {
                    problems.push(format!(
                        "{program} carries no icon (the resource its build script links)"
                    ));
                }
                let runtime = read.c_runtime_imports();
                if !runtime.is_empty() {
                    problems.push(format!(
                        "{program} links the C runtime dynamically: it imports {}",
                        runtime.join(", ")
                    ));
                }
            }
            Err(err) => problems.push(format!("{program}: {err:#}")),
        }
    }
    if arch == env::consts::ARCH && cfg!(windows) {
        let top = zipped::unpack(out, names)?;
        problems.extend(zipped::versions(
            &top,
            &[(CLI, "ned"), (GUI, "ned-editor")],
            version,
        ));
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::dist::fixtures::fake_inputs;
    use crate::testdir::TestDir;

    fn windows_inputs(dir: &TestDir, gui: &[u8], cli: &[u8]) -> Inputs {
        let inputs = fake_inputs(dir);
        dir.write(&inputs.root.join(README), "ned for Windows\n");
        fs::write(&inputs.gui, gui).unwrap();
        fs::write(&inputs.cli, cli).unwrap();
        inputs
    }

    #[test]
    fn a_packed_zip_passes_its_check_and_a_dynamic_c_runtime_does_not() {
        let dir = TestDir::new("dist-windows-pack");
        let good = windows_inputs(
            &dir,
            &pe::fake(pe::AMD64, pe::GUI, &["KERNEL32.dll", "USER32.dll"]),
            &pe::fake(pe::AMD64, pe::CONSOLE, &["KERNEL32.dll"]),
        );
        let items = items(&good).unwrap();
        let out = dir.path().join("out");
        let names = Names::new("0.1.0", "x86_64", System::Windows);
        zipped::pack(&out, &names, &items, Some(1_767_225_600)).unwrap();
        // The smoke run needs a Windows machine; the rest holds everywhere.
        let problems: Vec<String> = check(&out, &names, &items, "x86_64", "0.1.0")
            .unwrap()
            .into_iter()
            .filter(|problem| !problem.contains("--version") && !problem.contains("does not start"))
            .collect();
        assert_eq!(problems, Vec::<String>::new());

        fs::write(&good.gui, pe::fake(pe::AMD64, pe::CONSOLE, &["VCRUNTIME140.dll"])).unwrap();
        fs::write(&good.cli, pe::fake(pe::ARM64, pe::CONSOLE, &[])).unwrap();
        zipped::pack(&out, &names, &items, None).unwrap();
        let problems = check(&out, &names, &items, "x86_64", "0.1.0").unwrap();
        let has = |text: &str| problems.iter().any(|problem| problem.contains(text));
        assert!(
            has("ned-editor.exe links the C runtime dynamically: it imports VCRUNTIME140.dll"),
            "{problems:?}"
        );
        assert!(has("ned-editor.exe has subsystem 3, expected 2"), "{problems:?}");
        assert!(
            has("ned.exe is built for machine 0xaa64, not x86_64"),
            "{problems:?}"
        );
    }
}
