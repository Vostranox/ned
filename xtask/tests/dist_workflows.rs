// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Run workflow steps under the runner's default `bash -e` with stand-ins for `gh` and `git`.

#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod dist {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    const SHA: &str = "1111111111111111111111111111111111111111";

    /// The ID of the tag object or its target commit, depending on the fixture.
    const OTHER: &str = "2222222222222222222222222222222222222222";

    const GH: &str = r#"#!/bin/sh
line=gh
for arg in "$@"; do
  case "$arg" in
    *"
"*) arg="<text>" ;;
  esac
  line="$line $arg"
done
echo "$line" >> "$STUB_LOG"
if [ "$1 $2" = "release view" ]; then
  case "$STUB_RELEASE" in
    draft) echo true ;;
    published) echo false ;;
    *) echo "release not found" >&2; exit 1 ;;
  esac
fi
"#;

    const GIT: &str = r#"#!/bin/sh
[ "$1" = ls-remote ] || exit 2
[ "$STUB_OFFLINE" != true ] || exit 128
printf '%s' "$STUB_LS_REMOTE"
"#;

    fn workflow(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../.github/workflows/{name}"));
        fs::read_to_string(&path).expect("the workflow exists")
    }

    fn script(workflow: &str, name: &str) -> String {
        let lines: Vec<&str> = workflow.lines().collect();
        let step = lines
            .iter()
            .position(|line| line.trim() == format!("- name: {name}"))
            .expect("the step exists");
        let indent = |line: &str| line.len() - line.trim_start().len();
        let end = (step + 1..lines.len())
            .find(|&i| !lines[i].trim().is_empty() && indent(lines[i]) <= indent(lines[step]))
            .unwrap_or(lines.len());
        let run = (step + 1..end)
            .find(|&i| lines[i].trim() == "run: |")
            .expect("the step runs a script");
        let body = indent(lines[run + 1]);
        lines[run + 1..]
            .iter()
            .take_while(|line| line.trim().is_empty() || indent(line) >= body)
            .map(|line| line.get(body..).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn write_program(dir: &Path, program: &str, text: &str) {
        let path = dir.join("bin").join(program);
        fs::write(&path, text).expect("the stand-in is written");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("the stand-in is executable");
    }

    fn sandbox(name: &str) -> Sandbox {
        // Concurrent runs can share the target directory.
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("dist-workflows-{name}-{}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).expect("the old sandbox goes");
        }
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).expect("the sandbox is made");
        fs::create_dir(dir.join(".github")).expect("the workflow directory");
        fs::write(
            dir.join(".github/check-release-tag.sh"),
            include_str!("../../.github/check-release-tag.sh"),
        )
        .expect("the tag check is written");
        for (program, text) in [("gh", GH), ("git", GIT)] {
            write_program(&dir, program, text);
        }
        Sandbox(dir)
    }

    struct Sandbox(PathBuf);

    impl std::ops::Deref for Sandbox {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run(dir: &Path, script: &str, env: &[(&str, &str)]) -> Output {
        let path = format!(
            "{}:{}",
            dir.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // Inherited `AARCH64` or `STUB_RELEASE` would change the step's inputs.
        Command::new("bash")
            .args(["--noprofile", "--norc", "-e", "-c", script])
            .current_dir(dir)
            .env_clear()
            .env("PATH", path)
            .env("STUB_LOG", dir.join("log"))
            .env("GITHUB_OUTPUT", dir.join("output"))
            .env("GITHUB_SHA", SHA)
            .envs(env.iter().copied())
            .output()
            .expect("bash runs")
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    fn version_step(name: &str, env: &[(&str, &str)]) -> (Output, String) {
        let dir = sandbox(name);
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.1.0\"\n",
        )
        .expect("the manifest is written");
        let step = script(&workflow("release.yml"), "The version and the tag that names it");
        let out = run(&dir, &step, env);
        (out, read(&dir.join("output")))
    }

    fn dispatch(remote: &str) -> [(&'static str, &str); 4] {
        [
            ("GITHUB_REF_TYPE", "branch"),
            ("GITHUB_REF_NAME", "main"),
            ("STUB_LS_REMOTE", remote),
            ("AARCH64", "true"),
        ]
    }

    #[test]
    fn a_dispatch_stops_when_the_tag_names_another_commit() {
        let (out, output) = version_step("dispatch-untagged", &dispatch(""));
        assert!(out.status.success(), "{out:?}");
        assert!(output.contains("\"arch\": \"aarch64\""), "{output}");
        let annotated_here = format!("{OTHER}\trefs/tags/v0.1.0\n{SHA}\trefs/tags/v0.1.0^{{}}\n");
        let (out, _) = version_step("dispatch-tagged-here", &dispatch(&annotated_here));
        assert!(out.status.success(), "{out:?}");
        let elsewhere = format!("{SHA}\trefs/tags/v0.1.0\n{OTHER}\trefs/tags/v0.1.0^{{}}\n");
        let (out, output) = version_step("dispatch-tagged-elsewhere", &dispatch(&elsewhere));
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(&format!("names {OTHER}, not this commit")),
            "{out:?}"
        );
        assert_eq!(output, "");
    }

    #[test]
    fn a_tag_builds_linux_for_both_processors() {
        let env = [("GITHUB_REF_TYPE", "tag"), ("GITHUB_REF_NAME", "v0.1.0")];
        let (out, output) = version_step("tag", &env);
        assert!(out.status.success(), "{out:?}");
        for arch in ["x86_64", "aarch64"] {
            assert!(output.contains(&format!("\"arch\": \"{arch}\"")), "{output}");
        }
    }

    #[test]
    fn a_failed_lookup_is_not_an_absent_tag() {
        let mut env = dispatch("").to_vec();
        env.push(("STUB_OFFLINE", "true"));
        let (out, output) = version_step("dispatch-offline", &env);
        assert_eq!(out.status.code(), Some(128));
        assert!(output.is_empty());
    }

    const REQUIRED: [&str; 3] = ["x86_64-linux.tar.zst", "x86_64-windows.zip", "aarch64-macos.zip"];

    fn asset(dir: &Path, suffix: &str) {
        let name = format!("ned-0.1.0-{suffix}");
        let assets = dir.join("assets");
        fs::write(assets.join(&name), "abc").expect("the archive is written");
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        fs::write(assets.join(format!("{name}.sha256")), format!("{hash}  {name}\n"))
            .expect("the checksum is written");
    }

    fn draft_assets(name: &str) -> Sandbox {
        let dir = sandbox(name);
        fs::create_dir_all(dir.join("assets")).expect("the assets are made");
        for suffix in REQUIRED {
            asset(&dir, suffix);
        }
        dir
    }

    fn draft_step(dir: &Path, release: &str, extra: &[(&str, &str)]) -> (Output, String) {
        let step = script(&workflow("release.yml"), "Draft release");
        let mut env = vec![
            ("STUB_RELEASE", release),
            ("TAG", "v0.1.0"),
            ("VERSION", "0.1.0"),
            ("NOTES", "Linux: unpack the archive\nand install it.\n"),
        ];
        env.extend_from_slice(extra);
        let out = run(dir, &step, &env);
        (out, read(&dir.join("log")))
    }

    const CREATE: &str = "gh release create v0.1.0 \
                          assets/ned-0.1.0-x86_64-linux.tar.zst assets/ned-0.1.0-x86_64-linux.tar.zst.sha256 \
                          assets/ned-0.1.0-x86_64-windows.zip assets/ned-0.1.0-x86_64-windows.zip.sha256 \
                          assets/ned-0.1.0-aarch64-macos.zip assets/ned-0.1.0-aarch64-macos.zip.sha256 \
                          --draft --generate-notes --notes <text> --title ned 0.1.0 --target ";

    const DESKTOP: &str = include_str!("../../xtask/dist/linux/ned.desktop");

    fn linux_archive(dir: &Path) {
        let archive = dir.join("archive");
        for folder in [
            "bin",
            "share/ned/agents/adapters",
            "share/icons/hicolor/scalable/apps",
            "share/applications",
        ] {
            fs::create_dir_all(archive.join(folder)).expect("the archive layout");
        }
        write_program(&archive, "ned", "#!/bin/sh\nexit 0\n");
        write_program(&archive, "ned-editor", "#!/bin/sh\n");
        for helper in ["ned-edit", "ned-askpass"] {
            ned_platform::test_tools::symlink("ned", archive.join("bin").join(helper))
                .expect("the helper link");
        }
        fs::write(
            archive.join("install.sh"),
            include_str!("../dist/linux/install.sh"),
        )
        .expect("the installer");
        fs::write(archive.join("share/icons/hicolor/scalable/apps/ned.svg"), "icon").expect("the icon");
        fs::write(archive.join("share/applications/ned.desktop"), DESKTOP).expect("the relocatable launcher");
    }

    #[test]
    fn an_incomplete_linux_archive_leaves_the_installed_editor_alone() {
        let dir = sandbox("linux-incomplete");
        linux_archive(&dir);
        let home = dir.join("home");
        let installed = home.join(".local/bin/ned");
        fs::create_dir_all(home.join(".local/bin")).expect("the existing bin directory");
        fs::write(&installed, "previous build").expect("the previous installation");
        fs::remove_file(dir.join("archive/bin/ned-editor")).expect("remove the editor from the fixture");
        let out = run(
            &dir,
            "sh archive/install.sh",
            &[("HOME", home.to_str().expect("UTF-8 home"))],
        );
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Missing bin/ned-editor"));
        assert_eq!(read(&installed), "previous build");
    }

    #[test]
    fn the_release_links_to_the_optional_linux_install_and_the_launcher_works() {
        let dir = sandbox("linux-launcher");
        linux_archive(&dir);
        let linked = dir.join(r#"A & B|"$`\"#);
        fs::create_dir_all(linked.join(".local/bin")).expect("the existing bin directory");
        write_program(&dir, "ned", "#!/bin/sh\nexit 1\n");
        ned_platform::test_tools::symlink(dir.join("bin/ned"), linked.join(".local/bin/ned"))
            .expect("a source build link");
        write_program(
            &dir,
            "update-desktop-database",
            "#!/bin/sh\nprintf %s \"$1\" > \"$STUB_LOG\"\n",
        );

        let release = workflow("release.yml");
        assert!(release.contains("/blob/${{ needs.version.outputs.tag }}/.github/INSTALL.md"));
        let setup = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/INSTALL.md"))
            .expect("the setup guide linked from the release");
        assert!(setup.contains("`sh install.sh`"));
        let quoted = format!(
            r#"Exec="{}/A & B|\\"\\$\\`\\\\/.local/bin/ned" %F"#,
            dir.display()
        );
        for (home, xdg, exec) in [
            (linked, Some(dir.join("desktop data")), quoted.as_str()),
            (dir.join("100%"), None, "Exec=ned %F"),
            (dir.join("a=b"), None, "Exec=ned %F"),
        ] {
            let prefix = home.join(".local");
            let client = prefix.join("bin/ned");
            let mut env = vec![("HOME", home.to_str().expect("UTF-8 home"))];
            if let Some(data) = &xdg {
                env.push(("XDG_DATA_HOME", data.to_str().expect("UTF-8 data home")));
            }
            let out = run(&dir, "cd archive\nsh install.sh", &env);
            assert!(out.status.success(), "{home:?}: {out:?}");
            if exec == "Exec=ned %F" {
                let lookup = run(&dir, "PATH=\"$HOME/.local/bin:$PATH\"\ncommand -v ned", &env);
                assert_eq!(lookup.stdout, format!("{}\n", client.display()).as_bytes());
            }
            assert!(!client.is_symlink());
            assert_eq!(read(&client), read(&dir.join("archive/bin/ned")));
            assert_eq!(read(&dir.join("bin/ned")), "#!/bin/sh\nexit 1\n");
            assert!(prefix.join("bin/ned-editor").is_file());
            assert!(prefix.join("bin/ned-edit").is_symlink());
            assert!(prefix.join("bin/ned-askpass").is_symlink());
            assert!(prefix.join("share/ned/agents/adapters").is_dir());
            let data = xdg.unwrap_or_else(|| prefix.join("share"));
            let apps = data.join("applications");
            assert_eq!(read(&data.join("icons/hicolor/scalable/apps/ned.svg")), "icon");
            assert_eq!(
                read(&apps.join("ned.desktop")),
                DESKTOP.replace("Exec=ned %F", exec)
            );
            assert_eq!(read(&dir.join("log")), apps.to_str().expect("UTF-8 path"));
            assert_eq!(read(&dir.join("archive/share/applications/ned.desktop")), DESKTOP);
        }
    }

    #[test]
    fn the_draft_of_an_earlier_run_is_replaced_whole() {
        let remote = format!("{OTHER}\trefs/tags/v0.1.0\n{SHA}\trefs/tags/v0.1.0^{{}}\n");
        let (out, log) = draft_step(
            &draft_assets("draft-again"),
            "draft",
            &[("STUB_LS_REMOTE", &remote)],
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            log,
            format!(
                "gh release view v0.1.0 --json isDraft --jq .isDraft\n\
                 gh release delete v0.1.0 --yes\n{CREATE}{SHA}\n"
            )
        );
    }

    #[test]
    fn a_tag_publishes_the_release_after_its_files_are_there() {
        let env = [("GITHUB_REF_TYPE", "tag"), ("GITHUB_REF_NAME", "v0.1.0")];
        let (out, log) = draft_step(&draft_assets("tag-publishes"), "none", &env);
        assert!(out.status.success(), "{out:?}");
        assert!(
            log.ends_with(&format!("{CREATE}{SHA}\ngh release edit v0.1.0 --draft=false\n")),
            "{log}"
        );
    }

    #[test]
    fn a_published_release_is_never_touched() {
        let (out, log) = draft_step(&draft_assets("draft-published"), "published", &[]);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(log, "gh release view v0.1.0 --json isDraft --jq .isDraft\n");
    }

    #[test]
    fn a_moved_tag_or_failed_lookup_stops_before_deleting_or_creating_a_draft() {
        let remote = format!("{SHA}\trefs/tags/v0.1.0\n{OTHER}\trefs/tags/v0.1.0^{{}}\n");
        for kind in ["branch", "tag"] {
            for release in ["none", "draft"] {
                for lookup in [("STUB_LS_REMOTE", remote.as_str()), ("STUB_OFFLINE", "true")] {
                    let dir = draft_assets("draft-tag");
                    let (out, log) = draft_step(&dir, release, &[("GITHUB_REF_TYPE", kind), lookup]);
                    assert!(!out.status.success(), "{out:?}");
                    assert!(
                        !log.contains("release delete") && !log.contains("release create"),
                        "{log}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_missing_or_damaged_download_leaves_the_previous_draft_intact() {
        for suffix in REQUIRED.into_iter().chain(["source.tar.gz"]) {
            for damage in ["archive", "checksum", "changed", "wrong-name"] {
                let dir = draft_assets("draft-incomplete");
                asset(&dir, "source.tar.gz");
                let archive = dir.join(format!("assets/ned-0.1.0-{suffix}"));
                let checksum = dir.join(format!("assets/ned-0.1.0-{suffix}.sha256"));
                match damage {
                    "archive" => fs::remove_file(archive),
                    "checksum" => fs::remove_file(checksum),
                    "changed" => fs::write(archive, "changed"),
                    _ => fs::write(&checksum, read(&checksum).replace(suffix, "other")),
                }
                .expect("damage the download");
                let (out, log) = draft_step(&dir, "draft", &[("PRIVATE", "true")]);
                assert!(!out.status.success(), "{suffix} {damage}: {out:?}");
                assert!(log.is_empty(), "{log}");
            }
        }
    }

    /// A tag can move to different code after review, but a commit ID cannot.
    #[test]
    fn every_action_is_pinned_by_commit() {
        for name in [
            "cross.yml",
            "fast.yml",
            "full.yml",
            "macos.yml",
            "release.yml",
            "windows.yml",
        ] {
            let text = workflow(name);
            let actions: Vec<&str> = text
                .lines()
                .filter_map(|line| line.trim().trim_start_matches("- ").strip_prefix("uses: "))
                .filter(|action| !action.starts_with("./"))
                .collect();
            assert!(!actions.is_empty(), "{name}");
            for action in actions {
                let commit = action
                    .split_once('@')
                    .and_then(|(_, rest)| rest.split(' ').next());
                assert!(
                    commit.is_some_and(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit())),
                    "{name}: {action}"
                );
            }
        }
    }

    #[test]
    fn a_changed_zig_archive_is_never_unpacked() {
        let dir = sandbox("zig");
        let vendor = dir.join("vendor/libghostty-vt");
        fs::create_dir_all(&vendor).expect("the vendor directory is made");
        fs::write(
            vendor.join("PROVENANCE.toml"),
            include_str!("../../vendor/libghostty-vt/PROVENANCE.toml"),
        )
        .expect("the Zig pins are written");

        write_program(
            &dir,
            "curl",
            "#!/bin/sh\necho changed > \"$RUNNER_TEMP/zig.tar.xz\"\n",
        );
        write_program(&dir, "tar", "#!/bin/sh\necho tar >> \"$STUB_LOG\"\n");
        let step = script(&workflow("cross.yml"), "Install Zig for cross-compilation");
        let temp = dir.to_string_lossy();
        let out = run(&dir, &step, &[("RUNNER_TEMP", &temp), ("GITHUB_PATH", "paths")]);

        assert_eq!(read(&dir.join("zig.tar.xz")), "changed\n", "{out:?}");
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(read(&dir.join("log")), "");
        assert!(!dir.join("paths").exists());
    }

    #[test]
    fn a_changed_eza_archive_is_never_unpacked() {
        for name in ["fast.yml", "full.yml"] {
            let dir = sandbox(&format!("eza-{name}"));
            for (program, text) in [
                (
                    "curl",
                    "#!/bin/sh\necho changed | tee \"$RUNNER_TEMP/eza.tar.gz\"\n",
                ),
                ("sudo", "#!/bin/sh\necho \"sudo $*\" >> \"$STUB_LOG\"\n"),
                ("eza", "#!/bin/sh\n"),
            ] {
                write_program(&dir, program, text);
            }
            let step = script(&workflow(name), "eza 0.23.5");
            let temp = dir.to_string_lossy().into_owned();
            let out = run(&dir, &step, &[("RUNNER_TEMP", &temp)]);
            assert_eq!(out.status.code(), Some(1), "{name}: {out:?}");
            assert_eq!(read(&dir.join("log")), "", "{name}");
        }
    }
}
