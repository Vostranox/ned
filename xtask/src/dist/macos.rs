// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Build and check the macOS release zip. Arm64 requires a signature, so the bundle
//! is signed ad hoc without notarization.

use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::layout::{self, Inputs, Item, Names, System};
use super::{app, macho, zipped};
use crate::args::Args;
use crate::cmd;
use crate::repo::Repo;
use crate::report::{self, Status};

pub const README: (&str, &str) = ("xtask/dist/macos/README.md", "README.md");

/// Must match `MACOSX_DEPLOYMENT_TARGET` and the bundle minimum, in `otool` format.
pub const MIN_MACOS: &str = "13.0";

const PROGRAMS: [(&str, &str); 2] = [
    ("ned.app/Contents/MacOS/ned", "ned"),
    ("ned.app/Contents/MacOS/ned-editor", "ned-editor"),
];

const PLIST: &str = "ned.app/Contents/Info.plist";
const ICON: &str = "ned.app/Contents/Resources/ned.icns";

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
    let arch = match &target {
        Some(triple) => arch_of(triple)?,
        None => env::consts::ARCH,
    };
    if cmd::which("codesign").is_none() {
        bail!("`cargo xtask dist` needs codesign on PATH (the Xcode command line tools)");
    }
    let notices = super::third_party(repo)?;
    let licences = repo.target_dir().join(layout::LICENCES_ENTRY);
    let licence_problems = super::notices::write(repo, &licences, target.as_deref())?;
    if !licence_problems.is_empty() {
        return Ok(report::problems("dist", &licence_problems));
    }
    let (gui, cli) = built(repo, target.as_deref())?;
    let dir = gui.parent().context("a program without a directory")?;
    let bundle = dir.join(app::APP);
    app::assemble(&bundle, &gui, &cli, &repo.root, &version)?;
    app::sign(&bundle)?;
    let names = Names::new(&version, arch, System::Macos);
    let items = items(
        &Inputs {
            root: repo.root.clone(),
            gui,
            cli,
            notices,
            licences,
        },
        &bundle,
    )?;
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
    match triple.split_once("-apple-darwin") {
        Some((arch @ ("x86_64" | "aarch64"), "")) => Ok(arch),
        _ => {
            bail!("the macOS archive builds for aarch64-apple-darwin or x86_64-apple-darwin, not `{triple}`")
        }
    }
}

/// The host's build takes no `--target`, so it shares cargo's usual `dist` directory.
pub fn built(repo: &Repo, target: Option<&str>) -> Result<(PathBuf, PathBuf)> {
    match target {
        Some(triple) => super::build(repo, System::Macos, &["--target", triple]),
        None => super::build(repo, System::Macos, &[]),
    }
}

pub fn items(inputs: &Inputs, bundle: &Path) -> Result<Vec<Item>> {
    let mut items = app::items(bundle, app::APP)?;
    let (source, entry) = README;
    items.push(Item::file(
        entry,
        layout::input_file(&inputs.root, source)?,
        false,
    ));
    layout::licences(inputs, &mut items)?;
    layout::examples(inputs, &mut items, layout::EXAMPLES)?;
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

pub fn check(out: &Path, names: &Names, items: &[Item], arch: &str, version: &str) -> Result<Vec<String>> {
    let (entries, mut problems) = zipped::read(out, names, items)?;
    let cpu = macho::cpu_of(arch).context("an architecture without a Mach-O CPU type")?;
    for (program, _) in PROGRAMS {
        let Some(zipped::Entry::File(content, _)) = entries.get(program) else {
            problems.push(format!("{program} is not a file"));
            continue;
        };
        match macho::read(content) {
            Ok(read) => problems.extend(program_problems(program, &read, cpu, arch)),
            Err(err) => problems.push(format!("{program}: {err:#}")),
        }
    }
    match entries.get(PLIST) {
        Some(zipped::Entry::File(content, _)) => {
            problems.extend(app::plist_problems(&String::from_utf8_lossy(content), version));
        }
        _ => problems.push(format!("{PLIST} is not a file")),
    }
    match entries.get(ICON) {
        Some(zipped::Entry::File(content, _)) => problems.extend(app::icns_problems(content)),
        _ => problems.push(format!("{ICON} is not a file")),
    }
    if cfg!(target_os = "macos") {
        let top = zipped::unpack(out, names)?;
        problems.extend(app::verify_on_mac(&top.join(app::APP))?);
        if arch == env::consts::ARCH {
            problems.extend(zipped::versions(&top, &PROGRAMS, version));
        }
    }
    Ok(problems)
}

fn program_problems(program: &str, read: &macho::Program, cpu: u32, arch: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if read.cpu != cpu {
        problems.push(format!("{program} is built for CPU {:#x}, not {arch}", read.cpu));
    }
    match read.minos.as_deref() {
        Some(MIN_MACOS) => {}
        Some(minos) => problems.push(format!(
            "{program} runs from macOS {minos} on, not {MIN_MACOS} (MACOSX_DEPLOYMENT_TARGET)"
        )),
        None => problems.push(format!("{program} names no oldest macOS (LC_BUILD_VERSION)")),
    }
    if !read.signed {
        problems.push(format!("{program} is not signed"));
    }
    for library in read.foreign_libraries() {
        problems.push(format!("{program} loads {library}, which macOS does not ship"));
    }
    problems
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::dist::fixtures::fake_inputs;
    use crate::testdir::TestDir;

    const SYSTEM: &str = "/usr/lib/libSystem.B.dylib";

    fn macos_inputs(dir: &TestDir, gui: &[u8], cli: &[u8]) -> Inputs {
        let inputs = fake_inputs(dir);
        dir.write(&inputs.root.join(README.0), "# ned on macOS\n");
        fs::write(&inputs.gui, gui).unwrap();
        fs::write(&inputs.cli, cli).unwrap();
        inputs
    }

    fn bundle(inputs: &Inputs) -> PathBuf {
        let bundle = inputs.gui.parent().unwrap().join(app::APP);
        app::assemble(&bundle, &inputs.gui, &inputs.cli, &inputs.root, "0.1.0").unwrap();
        bundle
    }

    #[test]
    fn a_packed_archive_passes_its_check_and_a_wrong_build_does_not() {
        let dir = TestDir::new("dist-macos-pack");
        let good = macos_inputs(
            &dir,
            &macho::fake(macho::ARM64, (13, 0), true, &[SYSTEM]),
            &macho::fake(macho::ARM64, (13, 0), true, &[SYSTEM]),
        );
        let items = items(&good, &bundle(&good)).unwrap();
        let out = dir.path().join("out");
        let names = Names::new("0.1.0", "aarch64", System::Macos);
        zipped::pack(&out, &names, &items, Some(1_767_225_600)).unwrap();
        // Signature and launch checks require real programs on a Mac.
        let mac_only = |problem: &String| {
            problem.contains("codesign")
                || problem.contains("--version")
                || problem.contains("does not start")
        };
        let problems: Vec<String> = check(&out, &names, &items, "aarch64", "0.1.0")
            .unwrap()
            .into_iter()
            .filter(|problem| !mac_only(problem))
            .collect();
        assert_eq!(problems, Vec::<String>::new());

        fs::write(
            &good.gui,
            macho::fake(
                macho::ARM64,
                (15, 0),
                false,
                &[SYSTEM, "/opt/homebrew/lib/libzstd.1.dylib"],
            ),
        )
        .unwrap();
        fs::write(&good.cli, macho::fake(macho::X86_64, (13, 0), true, &[SYSTEM])).unwrap();
        let bad = bundle(&good);
        fs::write(
            bad.join("Contents/Info.plist"),
            app::info_plist("0.1.0").replace("<string>13.0</string>", "<string>15.0</string>"),
        )
        .unwrap();
        zipped::pack(&out, &names, &items, None).unwrap();
        let problems: Vec<String> = check(&out, &names, &items, "aarch64", "0.1.0")
            .unwrap()
            .into_iter()
            .filter(|problem| !mac_only(problem))
            .collect();
        assert_eq!(
            problems,
            [
                "ned.app/Contents/MacOS/ned is built for CPU 0x1000007, not aarch64",
                "ned.app/Contents/MacOS/ned-editor runs from macOS 15.0 on, not 13.0 (MACOSX_DEPLOYMENT_TARGET)",
                "ned.app/Contents/MacOS/ned-editor is not signed",
                "ned.app/Contents/MacOS/ned-editor loads /opt/homebrew/lib/libzstd.1.dylib, which macOS does not \
                 ship",
                "Info.plist: LSMinimumSystemVersion is `15.0`, not `13.0`",
            ]
        );

        // A broken layout can agree with the zip even when both omit required files.
        let mut short = items.clone();
        short.retain(|item| item.path != ICON && item.path != PROGRAMS[0].0);
        zipped::pack(&out, &names, &short, None).unwrap();
        let problems = check(&out, &names, &short, "aarch64", "0.1.0").unwrap();
        for missing in [PROGRAMS[0].0, ICON] {
            assert!(
                problems.contains(&format!("{missing} is not a file")),
                "{problems:?}"
            );
        }
    }

    #[test]
    #[ignore = "builds ned-editor and ned with the dist profile: run on a Mac"]
    fn the_real_programs_pack_and_pass_the_check() {
        let repo = Repo::locate().unwrap();
        let (gui, cli) = built(&repo, None).unwrap();
        let dir = TestDir::new("dist-macos-real");
        let mut inputs = fake_inputs(&dir);
        inputs.gui = gui;
        inputs.cli = cli;
        dir.write(
            &inputs.root.join(README.0),
            &fs::read_to_string(repo.path(README.0)).unwrap(),
        );
        let version = crate::dist::version(&repo).unwrap();
        let bundle = dir.path().join("build").join(app::APP);
        app::assemble(&bundle, &inputs.gui, &inputs.cli, &inputs.root, &version).unwrap();
        app::sign(&bundle).unwrap();
        let items = items(&inputs, &bundle).unwrap();
        let names = Names::new(&version, env::consts::ARCH, System::Macos);
        let out = dir.path().join("out");
        zipped::pack(&out, &names, &items, Some(1_767_225_600)).unwrap();
        assert_eq!(
            check(&out, &names, &items, env::consts::ARCH, &version).unwrap(),
            Vec::<String>::new()
        );
    }
}
