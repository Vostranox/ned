// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use super::stash::stash_push_op;

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread creates the selected files and checks the worktree after Git exits"
)]
fn large_stash_menu_selection_uses_literal_nul_separated_files() {
    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_core::value::Value;
    use ned_git::GitService;

    let mut args = vec!["-u".to_owned(), "--".to_owned()];
    args.extend((0..1000).map(|n| format!("name [{n:040}] with spaces")));
    let op = stash_push_op(&args);
    let inv = op.invocation();
    assert_eq!(
        inv.args(),
        [
            "stash",
            "push",
            "-u",
            "--pathspec-from-file=-",
            "--pathspec-file-nul"
        ]
    );
    let ned_git::cli::Input::Bytes(input) = inv.stdin() else {
        panic!("missing path list")
    };
    assert_eq!(input.as_ref(), format!("{}\0", args[2..].join("\0")).as_bytes());

    let mut h = Harness::new(HarnessOpts {
        services: ext::services("git"),
        ..HarnessOpts::default()
    })
    .unwrap();
    let dir = ext::git::call(&mut h, "fixture", vec![Value::from("demo")]).unwrap();
    ext::git::call(&mut h, "open", vec![dir]).unwrap();
    let repo = h
        .core()
        .read(|r| r.editor().ext.get::<GitService>().unwrap().repos().pop().unwrap())
        .unwrap();
    let root = &repo.paths().worktree;
    for name in &args[2..] {
        std::fs::write(root.join(name), "new\n").unwrap();
    }
    std::fs::write(root.join("outside"), "keep\n").unwrap();
    let read = |argv: &[&str]| {
        h.services_runtime()
            .block_on(crate::menus::read_git_bytes(&repo, argv))
            .unwrap()
    };
    let stashes = || read(&["stash", "list", "--format=%H"]);
    let index = || read(&["ls-files", "--stage", "-z"]);
    let (before, staged) = (stashes(), index());
    let result = h.services_runtime().block_on(repo.write(op));
    if ned_platform::RUNNING_ON_WINDOWS {
        let err = result.expect_err("Git would expand the selection in a cleanup command");
        assert!(err.to_string().contains("Select fewer files"), "{err}");
        assert_eq!(stashes(), before, "no stash was published");
        assert_eq!(index(), staged, "the index is unchanged");
        for name in &args[2..] {
            assert_eq!(std::fs::read(root.join(name)).unwrap(), b"new\n");
        }
        h.services_runtime()
            .block_on(repo.write(stash_push_op(&args[..4])))
            .expect("stash just two files");
        assert!(args[2..4].iter().all(|name| !root.join(name).exists()));
        assert!(args[4..].iter().all(|name| root.join(name).exists()));
    } else {
        result.expect("stash the selection");
        assert!(args[2..].iter().all(|name| !root.join(name).exists()));
    }
    let after = stashes();
    let mut lines = after.split_inclusive(|&b| b == b'\n');
    assert!(lines.next().is_some());
    assert!(
        lines.eq(before.split_inclusive(|&b| b == b'\n')),
        "exactly one new stash"
    );
    assert_eq!(std::fs::read(root.join("outside")).unwrap(), b"keep\n");
}

#[test]
fn directory_flags_belong_to_the_host_running_git() {
    use super::args::directory_args;
    use std::path::Path;

    let cwd = Path::new("/ssh:h:/repo");
    for flag in ["--output-directory=", "--template=", "--separate-git-dir="] {
        let mut args = [format!("{flag}/ssh:h:/repo/out dir")];
        assert!(directory_args(cwd, &mut args, &[flag]).is_ok());
        assert_eq!(args, [format!("{flag}/repo/out dir")]);
        for path in ["/ssh:elsewhere:/out", "/ssh:user@h:/out", "/local"] {
            assert!(directory_args(cwd, &mut [format!("{flag}{path}")], &[flag]).is_err());
        }
        assert!(directory_args(Path::new("/local"), &mut [format!("{flag}/ssh:h:/out")], &[flag]).is_err());
    }
}
