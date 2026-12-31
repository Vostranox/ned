// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Assemble `ned.app` for source builds and the macOS release zip.
//! The server links `ned-edit` and `ned-askpass` privately, so the bundle omits them.

use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use ned_platform::icon::Shape;
use ned_platform::open_with::EXTENSIONS;

use super::layout::{self, Item};
use super::macos::MIN_MACOS;
use crate::args::Args;
use crate::cmd;
use crate::repo::Repo;
use crate::report::Status;
use crate::tree;

pub const APP: &str = "ned.app";

pub const BUNDLE_ID: &str = "ned.editor";

/// The first program is the bundle executable.
pub const PROGRAMS: [&str; 2] = ["ned-editor", "ned"];

const ICON: &str = "ned.icns";

/// JSON, XML and HTML already conform to `public.text` for Open With.
const CONTENT_TYPES: [&str; 3] = ["public.text", "public.source-code", "public.script"];

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let target = args.value("target")?;
    args.finish()?;
    if !cfg!(target_os = "macos") {
        bail!(
            "`cargo xtask app` builds ned.app on macOS (it signs with codesign); elsewhere `cargo build \
             --release` builds ned-editor and ned"
        );
    }
    if cmd::which("codesign").is_none() {
        bail!("`cargo xtask app` needs codesign on PATH (the Xcode command line tools)");
    }
    let _lock = super::lock_target_dir(&repo.target_dir())?;
    let version = super::version(repo)?;
    let (gui, cli) = super::macos::built(repo, target.as_deref())?;
    let dir = gui.parent().context("a program without a directory")?;
    let app = dir.join(APP);
    assemble(&app, &gui, &cli, &repo.root, &version)?;
    sign(&app)?;
    println!("app: {}", app.display());
    println!(
        "app: the bare programs stay beside it: {}, {}",
        gui.display(),
        cli.display()
    );
    Ok(Status::Pass)
}

pub fn assemble(app: &Path, gui: &Path, cli: &Path, root: &Path, version: &str) -> Result<()> {
    tree::remove_dir_all_if_exists(app)?;
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    let resources = contents.join("Resources");
    for made in [&macos, &resources] {
        fs::create_dir_all(made).with_context(|| format!("cannot create {}", made.display()))?;
    }
    for (built, name) in [(gui, PROGRAMS[0]), (cli, PROGRAMS[1])] {
        let copy = macos.join(name);
        fs::copy(built, &copy).with_context(|| format!("cannot copy {}", built.display()))?;
        make_executable(&copy)?;
    }
    write(&contents.join("Info.plist"), info_plist(version).as_bytes())?;
    write(&contents.join("PkgInfo"), b"APPL????")?;
    write(&resources.join(ICON), &icns()?)?;
    for (path, source) in layout::data_files(root)? {
        let copy = resources.join(&path);
        if let Some(parent) = copy.parent() {
            fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::copy(&source, &copy).with_context(|| format!("cannot copy {}", source.display()))?;
    }
    Ok(())
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes).with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("cannot make {} executable", path.display()))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Sign nested code first so the bundle seal covers it.
pub fn sign(app: &Path) -> Result<()> {
    let nested = app.join("Contents/MacOS").join(PROGRAMS[1]);
    for code in [nested.as_path(), app] {
        cmd::stdout(
            Command::new("codesign")
                .args(["--force", "--sign", "-"])
                .arg(code),
        )?;
    }
    Ok(())
}

pub fn items(app: &Path, entry: &str) -> Result<Vec<Item>> {
    let mut items = Vec::new();
    collect(app, &format!("{entry}/"), &mut items)?;
    items.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(items)
}

fn collect(dir: &Path, prefix: &str, items: &mut Vec<Item>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
        let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
        let kind = entry
            .file_type()
            .with_context(|| format!("cannot read {}", entry.path().display()))?;
        if kind.is_dir() {
            collect(&entry.path(), &format!("{path}/"), items)?;
        } else if kind.is_file() {
            let program = PROGRAMS
                .iter()
                .any(|name| path.ends_with(&format!("/Contents/MacOS/{name}")));
            items.push(Item::file(path, entry.path(), program));
        } else {
            bail!("{} is neither a file nor a directory", entry.path().display());
        }
    }
    Ok(())
}

/// `EXTENSIONS` covers files for which macOS knows no text type.
pub fn info_plist(version: &str) -> String {
    let strings = |values: &[&str]| -> String {
        values
            .iter()
            .map(|value| format!("\t\t\t\t<string>{value}</string>\n"))
            .collect()
    };
    let document = |key: &str, values: &[&str], name: &str| {
        format!(
            "\t\t<dict>\n\t\t\t<key>{key}</key>\n\t\t\t<array>\n{}\t\t\t</array>\n\
             \t\t\t<key>CFBundleTypeName</key>\n\t\t\t<string>{name}</string>\n\
             \t\t\t<key>CFBundleTypeRole</key>\n\t\t\t<string>Editor</string>\n\
             \t\t\t<key>LSHandlerRank</key>\n\t\t\t<string>Alternate</string>\n\t\t</dict>\n",
            strings(values)
        )
    };
    let pairs = [
        ("CFBundleDevelopmentRegion", "en"),
        ("CFBundleDisplayName", ned_platform::PRODUCT_NAME),
        ("CFBundleExecutable", PROGRAMS[0]),
        ("CFBundleIconFile", ICON),
        ("CFBundleIdentifier", BUNDLE_ID),
        ("CFBundleInfoDictionaryVersion", "6.0"),
        ("CFBundleName", ned_platform::PRODUCT_NAME),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleShortVersionString", version),
        ("CFBundleVersion", version),
        ("LSApplicationCategoryType", "public.app-category.developer-tools"),
        ("LSMinimumSystemVersion", MIN_MACOS),
    ];
    let mut text = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n",
    );
    text.push_str("\t<key>CFBundleDocumentTypes</key>\n\t<array>\n");
    text.push_str(&document("LSItemContentTypes", &CONTENT_TYPES, "Text"));
    text.push_str(&document("CFBundleTypeExtensions", EXTENSIONS, "Source code"));
    text.push_str("\t</array>\n");
    for (key, value) in pairs {
        text.push_str(&format!("\t<key>{key}</key>\n\t<string>{value}</string>\n"));
    }
    text.push_str("\t<key>NSHighResolutionCapable</key>\n\t<true/>\n</dict>\n</plist>\n");
    text
}

/// Keys in nested document type dictionaries must not count as bundle keys.
fn plist_strings(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut lines = text.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        match line {
            "<dict>" => depth += 1,
            "</dict>" => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth != 1 {
            continue;
        }
        let Some(key) = line
            .strip_prefix("<key>")
            .and_then(|rest| rest.strip_suffix("</key>"))
        else {
            continue;
        };
        let value = lines
            .peek()
            .and_then(|next| next.strip_prefix("<string>"))
            .and_then(|rest| rest.strip_suffix("</string>"));
        if let Some(value) = value {
            found.push((key.to_owned(), value.to_owned()));
        }
    }
    found
}

pub fn plist_problems(text: &str, version: &str) -> Vec<String> {
    let found = plist_strings(text);
    let wanted = [
        ("CFBundleName", ned_platform::PRODUCT_NAME),
        ("CFBundleDisplayName", ned_platform::PRODUCT_NAME),
        ("CFBundleExecutable", PROGRAMS[0]),
        ("CFBundleIdentifier", BUNDLE_ID),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleIconFile", ICON),
        ("CFBundleShortVersionString", version),
        ("CFBundleVersion", version),
        ("LSMinimumSystemVersion", MIN_MACOS),
    ];
    let mut problems = Vec::new();
    for (key, value) in wanted {
        match found.iter().find(|(name, _)| name == key) {
            Some((_, got)) if got == value => {}
            Some((_, got)) => problems.push(format!("Info.plist: {key} is `{got}`, not `{value}`")),
            None => problems.push(format!("Info.plist: {key} is missing")),
        }
    }
    if !text.contains("<key>NSHighResolutionCapable</key>\n\t<true/>") {
        problems.push("Info.plist: NSHighResolutionCapable is not true".to_owned());
    }
    if !text.contains("<key>CFBundleDocumentTypes</key>") {
        problems.push("Info.plist: no CFBundleDocumentTypes (Open With)".to_owned());
    }
    problems
}

/// An `icns` type and its pixel size. Several types share a size.
const ICON_IMAGES: [(&[u8; 4], u32); 10] = [
    (b"icp4", 16),
    (b"icp5", 32),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic07", 128),
    (b"ic13", 256),
    (b"ic08", 256),
    (b"ic14", 512),
    (b"ic09", 512),
    (b"ic10", 1024),
];

pub fn icns() -> Result<Vec<u8>> {
    let mut body = Vec::new();
    for (kind, size) in ICON_IMAGES {
        let png = crate::icons::png(size, Shape::Mac)?;
        body.extend_from_slice(kind);
        body.extend_from_slice(&u32::try_from(png.len() + 8)?.to_be_bytes());
        body.extend_from_slice(&png);
    }
    let mut icns = Vec::with_capacity(body.len() + 8);
    icns.extend_from_slice(b"icns");
    icns.extend_from_slice(&u32::try_from(body.len() + 8)?.to_be_bytes());
    icns.extend_from_slice(&body);
    Ok(icns)
}

pub fn icns_problems(bytes: &[u8]) -> Vec<String> {
    let mut problems = Vec::new();
    let be = |at: usize| -> Option<usize> {
        let word: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(word)).ok()
    };
    if bytes.get(..4) != Some(b"icns") || be(4) != Some(bytes.len()) {
        return vec![format!("{ICON} is not an icns file")];
    }
    let mut at = 8;
    let mut count = 0;
    let mut kinds = Vec::new();
    while at < bytes.len() {
        let (Some(kind), Some(len)) = (bytes.get(at..at + 4), be(at + 4)) else {
            problems.push(format!("{ICON}: a truncated entry at {at}"));
            break;
        };
        let Some(data) = bytes.get(at + 8..at + len) else {
            problems.push(format!("{ICON}: a truncated entry at {at}"));
            break;
        };
        let decoded = png::Decoder::new(Cursor::new(data)).read_info();
        let wanted = ICON_IMAGES.iter().find(|(name, _)| name.as_slice() == kind);
        match (decoded, wanted) {
            (Ok(reader), Some((_, size)))
                if reader.info().width == *size && reader.info().height == *size => {}
            (_, wanted) => problems.push(format!(
                "{ICON}: the entry {} is not a PNG of {} pixels",
                String::from_utf8_lossy(kind),
                wanted.map_or(0, |(_, size)| *size)
            )),
        }
        count += 1;
        kinds.push(kind);
        at += len.max(8);
    }
    if count != ICON_IMAGES.len() {
        problems.push(format!("{ICON} holds {count} images, not {}", ICON_IMAGES.len()));
    }
    for (kind, _) in ICON_IMAGES {
        let times = kinds.iter().filter(|found| **found == kind.as_slice()).count();
        if times != 1 {
            problems.push(format!(
                "{ICON} holds the image {} {times} times, not once",
                String::from_utf8_lossy(kind)
            ));
        }
    }
    problems
}

pub fn verify_on_mac(app: &Path) -> Result<Vec<String>> {
    let mut problems = Vec::new();
    let checks: [(&str, Vec<&std::ffi::OsStr>); 2] = [
        ("plutil", vec!["-lint".as_ref()]),
        (
            "codesign",
            vec!["--verify".as_ref(), "--strict".as_ref(), "--deep".as_ref()],
        ),
    ];
    let plist = app.join("Contents/Info.plist");
    for (program, args) in checks {
        let subject = if program == "plutil" { plist.as_path() } else { app };
        let done = cmd::output(Command::new(program).args(args).arg(subject))?;
        if !done.status.success() {
            problems.push(format!(
                "{APP}: `{program}` rejects it: {}{}",
                String::from_utf8_lossy(&done.stdout).trim(),
                String::from_utf8_lossy(&done.stderr).trim()
            ));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::fixtures::fake_inputs;
    use crate::testdir::TestDir;

    #[test]
    fn a_nested_key_does_not_satisfy_a_bundle_key() {
        let text = info_plist("1.2.3");
        let moved = text
            .replace("\t<key>LSMinimumSystemVersion</key>", "\t<key>LSMinimumSystemVersionGone</key>")
            .replace(
                "<dict>\n\t<key>CFBundleDocumentTypes</key>",
                &format!(
                    "<dict>\n\t<key>X</key>\n\t<dict>\n\t\t<key>LSMinimumSystemVersion</key>\n\t\t<string>{MIN_MACOS}</string>\n\t</dict>\n\t<key>CFBundleDocumentTypes</key>"
                ),
            );
        assert_ne!(moved, text);
        assert_eq!(
            plist_problems(&moved, "1.2.3"),
            ["Info.plist: LSMinimumSystemVersion is missing"]
        );
    }

    #[test]
    fn the_assembled_bundle_holds_the_programs_the_plist_the_icon_and_the_grammars() {
        let dir = TestDir::new("dist-app");
        let inputs = fake_inputs(&dir);
        let out = dir.path().join("out");
        fs::create_dir_all(&out).unwrap();
        let app = out.join(APP);
        assemble(&app, &inputs.gui, &inputs.cli, &inputs.root, "0.1.0").unwrap();
        // A second build must replace the existing bundle.
        assemble(&app, &inputs.gui, &inputs.cli, &inputs.root, "0.1.0").unwrap();
        let items = items(&app, APP).unwrap();
        let listed: Vec<(&str, bool)> = items
            .iter()
            .map(|item| match &item.content {
                layout::Content::File { executable, .. } => (item.path.as_str(), *executable),
                layout::Content::Link(_) => (item.path.as_str(), false),
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("ned.app/Contents/Info.plist", false),
                ("ned.app/Contents/MacOS/ned", true),
                ("ned.app/Contents/MacOS/ned-editor", true),
                ("ned.app/Contents/PkgInfo", false),
                ("ned.app/Contents/Resources/ned.icns", false),
                (
                    "ned.app/Contents/Resources/share/ned/agents/adapters/claude/package-lock.json",
                    false
                ),
                (
                    "ned.app/Contents/Resources/share/ned/agents/adapters/claude/package.json",
                    false
                ),
                (
                    "ned.app/Contents/Resources/share/ned/agents/adapters/codex/package-lock.json",
                    false
                ),
                (
                    "ned.app/Contents/Resources/share/ned/agents/adapters/codex/package.json",
                    false
                ),
                (
                    "ned.app/Contents/Resources/share/ned/grammars/regex/LICENSE",
                    false
                ),
                (
                    "ned.app/Contents/Resources/share/ned/grammars/regex/PROVENANCE.toml",
                    false
                ),
                (
                    "ned.app/Contents/Resources/share/ned/grammars/regex/src/parser.c",
                    false
                ),
            ]
        );
        assert_eq!(
            fs::read(app.join("Contents/MacOS/ned-editor")).unwrap(),
            fs::read(&inputs.gui).unwrap()
        );
        let plist = fs::read_to_string(app.join("Contents/Info.plist")).unwrap();
        assert_eq!(plist_problems(&plist, "0.1.0"), Vec::<String>::new());
        assert!(inputs.gui.is_file() && inputs.cli.is_file());
    }
}
