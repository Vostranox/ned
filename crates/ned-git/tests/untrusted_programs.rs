// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use ned_base::CancelToken;
use ned_git::blobs::BlobCache;
use ned_git::checkpoint::USER_SESSION;
use ned_git::cli::Invocation;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_git::{GitError, NetworkOp, RepoHandle, Scopes, WriteOp};
use support::{Engine, Scratch, engine, git, git_ok, open_fixture, scratch, wait_until};

fn program(name: &str) -> String {
    format!("echo {name} >> \"$(git rev-parse --absolute-git-dir)/ran\"; cat")
}

/// Reads and clears the log of programs that ran.
fn ran(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for file in [dir.join(".git/ran"), dir.join(".git/modules/lib/ran")] {
        if let Ok(text) = std::fs::read_to_string(&file) {
            names.extend(text.lines().map(str::to_owned));
            std::fs::remove_file(&file).expect("forgotten");
        }
    }
    names.sort();
    names.dedup();
    names
}

/// The stale index entry for `a.txt` forces Git to run the clean filter.
fn hostile(name: &str) -> (Scratch, PathBuf) {
    let root = scratch(name);
    support::fixture("changes", &root);
    let dir = root.join("changes");
    std::fs::write(dir.join(".git/info/attributes"), "* filter=own diff=own\n").expect("attributes");
    for (key, name) in [
        ("filter.own.clean", "clean"),
        ("filter.own.smudge", "smudge"),
        ("diff.own.textconv", "textconv"),
        ("core.fsmonitor", "monitor"),
    ] {
        git_ok(&dir, &["config", key, &program(name)]);
    }
    let _ = ran(&dir);
    (root, dir)
}

fn superproject(name: &str) -> (Scratch, PathBuf, String) {
    let root = scratch(name);
    support::fixture("super", &root);
    let dir = root.join("super");
    let lib = git_ok(&dir, &["ls-files", "-s"])
        .lines()
        .find_map(|line| {
            line.strip_prefix("160000 ")?
                .split_once('\t')
                .map(|(_, path)| path.to_owned())
        })
        .expect("a submodule");
    (root, dir, lib)
}

fn touches(marker: &Path) -> String {
    format!("echo ran >> '{}'; true", marker.display())
}

fn open(engine: &Engine, dir: &Path) -> RepoHandle {
    engine
        .rt
        .block_on(engine.service.open(dir))
        .expect("the repository opens")
}

fn read(engine: &Engine, repo: &RepoHandle, args: &[&str]) -> String {
    let inv = Invocation::new(Classes::READ | Classes::READ_INDEX, args.iter().copied());
    let out = engine
        .rt
        .block_on(repo.run(inv, CancelToken::detached()))
        .and_then(|out| out.checked("read"))
        .expect("the read runs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn refused(result: Result<impl std::fmt::Debug, GitError>) -> String {
    match result {
        Err(GitError::Untrusted { names }) => names.to_string(),
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn a_files_base_does_not_run_the_repositorys_filter() {
    let engine = engine(|_| {});
    let (_root, dir) = hostile("untrusted-base");
    let repo = open(&engine, &dir);
    let cache = BlobCache::new(repo.clone());
    let base = || {
        engine
            .rt
            .block_on(cache.get("HEAD", Path::new("a.txt"), CancelToken::detached()))
    };
    assert_eq!(refused(base()), "filter.own.clean, filter.own.smudge");
    assert_eq!(ran(&dir), [""; 0]);

    engine.trust_repositories();
    assert!(base().expect("the trusted filter runs").is_some());
    assert!(ran(&dir).contains(&"smudge".to_owned()));
}

#[test]
fn a_filter_the_user_names_alike_runs() {
    let mut env = support::base_env();
    let home = scratch("untrusted-home");
    let users = home.join("gitconfig");
    env.retain(|(name, _)| name != "GIT_CONFIG_GLOBAL");
    env.push(("GIT_CONFIG_GLOBAL".into(), users.clone().into_os_string()));
    let engine = support::engine_with_env(env, |_| {});
    let (_root, dir) = hostile("untrusted-alike");
    for key in ["filter.own.clean", "filter.own.smudge"] {
        let value = git_ok(&dir, &["config", key]);
        let file = users.to_string_lossy();
        git_ok(&dir, &["config", "--file", &file, key, value.trim_end()]);
    }
    let repo = open(&engine, &dir);
    let cache = BlobCache::new(repo.clone());
    let base = engine
        .rt
        .block_on(cache.get("HEAD", Path::new("a.txt"), CancelToken::detached()));
    assert!(base.expect("the user's own filter runs").is_some());
    assert_eq!(ran(&dir), ["smudge"]);
    assert_eq!(
        repo.snapshot().left_out.as_deref(),
        Some("core.fsmonitor, diff.own.textconv")
    );

    // The repository still names the same filter, but the user no longer does.
    let file = users.to_string_lossy();
    git_ok(&dir, &["config", "--file", &file, "--unset", "filter.own.smudge"]);
    let base =
        engine
            .rt
            .block_on(BlobCache::new(repo).get("HEAD", Path::new("a.txt"), CancelToken::detached()));
    assert!(refused(base).contains("filter.own.smudge"));
    assert_eq!(ran(&dir), [""; 0]);
}

#[test]
fn reads_run_none_of_the_repositorys_programs() {
    let engine = engine(|_| {});
    let (_root, dir) = hostile("untrusted-reads");
    let repo = open(&engine, &dir);
    assert_eq!(
        repo.snapshot().left_out.as_deref(),
        Some("core.fsmonitor, filter.own.clean, filter.own.smudge and 1 more"),
        "the first snapshot says so"
    );
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::STATUS_BUFFER))
        .expect("a refresh");
    assert_eq!(snapshot.error, None);
    assert!(
        !snapshot.unstaged.is_empty(),
        "the changes show as git stores them"
    );
    let files = read(&engine, &repo, &["ls-files", "-z", "-c", "-o", "--deduplicate"]);
    assert!(files.contains("a.txt"), "{files}");
    for args in [
        &["diff", "--ext-diff", "--textconv"][..],
        &["log", "-p", "-1"],
        &["show", "HEAD"],
        &["blame", "--", "a.txt"],
    ] {
        assert!(!read(&engine, &repo, args).is_empty(), "{args:?}");
    }
    assert_eq!(ran(&dir), [""; 0]);

    engine.trust_repositories();
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::STATUS_BUFFER))
        .expect("a refresh");
    assert_eq!(snapshot.left_out, None);
    let mut programs = ran(&dir);
    assert!(
        !programs.iter().any(|name| name == "textconv"),
        "status needs the file's own lines"
    );
    assert!(!read(&engine, &repo, &["diff", "--textconv"]).is_empty());
    programs.extend(ran(&dir));
    programs.sort();
    programs.dedup();
    assert_eq!(
        programs,
        ["clean", "monitor", "smudge", "textconv"],
        "trusted, they run as in git, which checks a blob out for its conversion"
    );
}

#[test]
fn a_program_added_later_does_not_run_either() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "untrusted-later", &engine);
    git_ok(&dir, &["config", "include.path", "../shared.gitconfig"]);
    assert!(!read(&engine, &repo, &["status"]).is_empty());
    assert_eq!(repo.snapshot().left_out, None, "nothing is named yet");
    // A pull can supply the included file without changing .git/config.
    let shared = dir.join("shared.gitconfig");
    git_ok(
        &dir,
        &[
            "config",
            "--file",
            &shared.to_string_lossy(),
            "core.fsmonitor",
            &program("monitor"),
        ],
    );
    assert!(!read(&engine, &repo, &["status"]).is_empty());
    assert_eq!(ran(&dir), [""; 0]);
    git_ok(&dir, &["config", "--unset", "include.path"]);
    git_ok(&dir, &["config", "core.fsmonitor", &program("monitor")]);
    assert!(!read(&engine, &repo, &["status"]).is_empty());
    assert_eq!(ran(&dir), [""; 0]);
}

#[test]
fn a_program_added_behind_a_link_does_not_run() {
    let engine = engine(|_| {});
    let (repo, dir) = open_fixture("changes", "untrusted-link", &engine);
    let (config, target) = (dir.join(".git/config"), dir.join("shared.gitconfig"));
    std::fs::rename(&config, &target).expect("the configuration moves");
    if !ned_platform::test_tools::symlink_or_skip(&target, &config) {
        return;
    }
    assert!(!read(&engine, &repo, &["status"]).is_empty());
    let mut text = std::fs::read_to_string(&target).expect("the configuration");
    text.push_str("[core]\n\tfsmonitor = \"touch .git/ran\"\n");
    std::fs::write(&target, text).expect("a changed configuration");
    assert!(!read(&engine, &repo, &["status"]).is_empty());
    assert!(!dir.join(".git/ran").exists());
    let programs = engine.rt.block_on(repo.programs()).expect("the programs");
    assert_eq!(programs.keys(), ["core.fsmonitor"]);
}

#[test]
fn links_back_to_the_repository_end_the_search() {
    let engine = engine(|_| {});
    let root = scratch("untrusted-loop");
    support::fixture("changes", &root);
    let dir = root.join("changes");
    let head = git_ok(&dir, &["rev-parse", "HEAD"]);
    for name in ["one", "two", "three"] {
        if !ned_platform::test_tools::symlink_or_skip(&dir, dir.join(name)) {
            return;
        }
        let entry = format!("160000,{},{name}", head.trim_end());
        git_ok(&dir, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    git_ok(&dir, &["config", "core.fsmonitor", &program("monitor")]);
    let repo = open(&engine, &dir);
    assert_eq!(repo.snapshot().left_out.as_deref(), Some("core.fsmonitor"));
}

/// The refspecs of an unpacked archive can map a branch to any text.
#[test]
fn an_upstream_is_no_option() {
    let engine = engine(|_| {});
    let root = scratch("untrusted-upstream");
    support::fixture("changes", &root);
    let dir = root.join("changes");
    let out = root.join("out");
    std::fs::create_dir(&out).expect("a folder");
    let branch = git_ok(&dir, &["symbolic-ref", "--short", "HEAD"]);
    let branch = branch.trim_end();
    let mapped = out.to_string_lossy().replace('\\', "/");
    for (key, value) in [
        ("remote.origin.url", "../none"),
        (
            "remote.origin.fetch",
            &*format!("+refs/heads/*:--output={mapped}/*"),
        ),
        ("remote.pushDefault", "origin"),
        (&*format!("branch.{branch}.remote"), "origin"),
        (
            &*format!("branch.{branch}.merge"),
            &*format!("refs/heads/{branch}"),
        ),
    ] {
        git_ok(&dir, &["config", "--replace-all", key, value]);
    }
    let repo = open(&engine, &dir);
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    assert_eq!((&snapshot.head.upstream, &snapshot.head.push), (&None, &None));
    let written = std::fs::read_dir(&out).expect("the folder").count();
    assert_eq!(written, 0, "git wrote its log there");
}

#[test]
fn a_status_reads_no_name_as_an_option() {
    let engine = engine(|_| {});
    let root = scratch("untrusted-names");
    support::fixture("changes", &root);
    let dir = root.join("changes");
    git_ok(&dir, &["update-ref", "refs/tags/--output=tag", "HEAD"]);
    let next = git_ok(&dir, &["describe", "--contains", "HEAD"]);
    assert!(
        next.starts_with("--output=tag"),
        "the status asks about it: {next}"
    );
    let state = dir.join(".git/rebase-merge");
    std::fs::create_dir(&state).expect("a rebase");
    for name in ["onto", "stopped-sha"] {
        std::fs::write(state.join(name), format!("--output={name}\n")).expect(name);
    }
    let files = || {
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .expect("the worktree")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        names.sort();
        names
    };
    let before = files();
    let repo = open(&engine, &dir);
    let snapshot = engine
        .rt
        .block_on(repo.refreshed(Scopes::all()))
        .expect("a refresh");
    assert!(snapshot.sequence.is_some(), "a rebase shows");
    assert_eq!(files(), before);
}

#[test]
fn a_submodules_programs_do_not_run() {
    let engine = engine(|_| {});
    let (root, dir, lib) = superproject("untrusted-submodule");
    let module = dir.join(&lib);
    git_ok(&module, &["config", "core.fsmonitor", &program("monitor")]);
    let marker = PathBuf::from(git_ok(&module, &["rev-parse", "--absolute-git-dir"]).trim()).join("ran");
    let _ = std::fs::remove_file(&marker);
    let repo = open(&engine, &dir);
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(!marker.exists(), "the status of {lib} ran its monitor");
    assert_eq!(repo.snapshot().left_out.as_deref(), Some("core.fsmonitor"));
    let programs = engine.rt.block_on(repo.programs()).expect("the programs");
    assert!(
        programs.listing().starts_with(&format!("# {lib}/\n")),
        "{}",
        programs.listing()
    );

    // Switching the submodule's branch can activate an include without changing its config file.
    let included = root.join("included");
    let monitor = program("monitor");
    git_ok(&module, &["config", "--unset", "core.fsmonitor"]);
    git_ok(
        &module,
        &[
            "config",
            "--file",
            &included.to_string_lossy(),
            "core.fsmonitor",
            &monitor,
        ],
    );
    let path = included.to_string_lossy().into_owned();
    git_ok(&module, &["config", "includeIf.onbranch:topic.path", &path]);
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    git_ok(&module, &["branch", "topic"]);
    git_ok(&module, &["symbolic-ref", "HEAD", "refs/heads/topic"]);
    let _ = std::fs::remove_file(&marker);
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(!marker.exists(), "the branch's configuration ran its monitor");

    engine.trust_repositories();
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(marker.exists(), "trusted, it runs");
}

/// Git reads a submodule's `commondir` as it stands: `gitdir: ` belongs to the name there.
#[test]
fn a_submodules_common_directory_is_found_as_git_finds_it() {
    let engine = engine(|_| {});
    let (root, dir, lib) = superproject("untrusted-common");
    let marker = root.join("ran");
    let git_dir = PathBuf::from(git_ok(&dir.join(&lib), &["rev-parse", "--absolute-git-dir"]).trim());
    let name = if ned_platform::RUNNING_ON_WINDOWS {
        "common"
    } else {
        "gitdir: common"
    };
    let common = git_dir.join(name);
    std::fs::create_dir(&common).expect("a common directory");
    for file in ["config", "objects", "refs", "packed-refs", "info", "hooks"] {
        // A fixture need not have them all.
        let _ = std::fs::rename(git_dir.join(file), common.join(file));
    }
    std::fs::write(git_dir.join("commondir"), format!("{name}\n")).expect("commondir");
    let config = common.join("config").to_string_lossy().into_owned();
    let _ = git(&dir, &["config", "--file", &config, "--unset", "core.worktree"]);
    git_ok(
        &dir,
        &["config", "--file", &config, "core.fsmonitor", &touches(&marker)],
    );
    let repo = open(&engine, &dir);
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(!marker.exists());
    assert_eq!(repo.snapshot().left_out.as_deref(), Some("core.fsmonitor"));

    engine.trust_repositories();
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(marker.exists(), "trusted, it runs");
}

/// `core.worktree` also relocates nested submodule lookups.
#[test]
fn a_submodule_with_its_worktree_elsewhere_is_followed() {
    let engine = engine(|_| {});
    let (root, dir, lib) = superproject("untrusted-elsewhere");
    let marker = root.join("ran");
    let nested = root.join("elsewhere/nested");
    std::fs::create_dir_all(&nested).expect("a folder");
    git_ok(&nested, &["init", "-q"]);
    git_ok(&nested, &["commit", "-q", "--allow-empty", "-m", "nested"]);
    git_ok(&nested, &["config", "core.fsmonitor", &touches(&marker)]);
    let head = git_ok(&nested, &["rev-parse", "HEAD"]);
    let module = dir.join(&lib);
    let entry = format!("160000,{},nested", head.trim_end());
    git_ok(&module, &["update-index", "--add", "--cacheinfo", &entry]);
    let elsewhere = root.join("elsewhere").to_string_lossy().into_owned();
    git_ok(&module, &["config", "core.worktree", &elsewhere]);
    let repo = open(&engine, &dir);
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(!marker.exists());
    assert_eq!(repo.snapshot().left_out.as_deref(), Some("core.fsmonitor"));

    engine.trust_repositories();
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(marker.exists(), "trusted, it runs");
}

/// Git honors another owner's config when entering a submodule.
#[test]
fn a_submodule_of_another_owner_is_read() {
    let (root, dir, lib) = superproject("untrusted-owner");
    let marker = root.join("ran");
    git_ok(&dir.join(&lib), &["config", "core.fsmonitor", &touches(&marker)]);
    let users = root.join("gitconfig");
    let top = ned_platform::path::canonical(&dir).expect("canonical");
    let file = users.to_string_lossy();
    let top = top.to_string_lossy().replace('\\', "/");
    git_ok(&dir, &["config", "--file", &file, "safe.directory", &top]);
    let mut env = support::base_env();
    env.retain(|(name, _)| name != "GIT_CONFIG_GLOBAL");
    env.push(("GIT_CONFIG_GLOBAL".into(), users.clone().into_os_string()));
    env.push(("GIT_TEST_ASSUME_DIFFERENT_OWNER".into(), "1".into()));
    let engine = support::engine_with_env(env, |_| {});
    let repo = open(&engine, &dir);
    let _ = read(&engine, &repo, &["status", "--porcelain=v2"]);
    assert!(!marker.exists());
    assert_eq!(repo.snapshot().left_out.as_deref(), Some("core.fsmonitor"));
}

/// `diff.submodule=diff` starts a new diff without the outer command's options.
#[test]
fn a_submodules_external_diff_does_not_run() {
    let engine = engine(|_| {});
    let (root, dir, lib) = superproject("untrusted-external");
    let module = dir.join(&lib);
    let change = |text: &str| {
        std::fs::write(module.join("new.txt"), text).expect("a change");
        git_ok(&module, &["add", "."]);
        git_ok(&module, &["commit", "-qm", text]);
        git_ok(&dir, &["add", &lib]);
    };
    let modules = std::fs::read_to_string(dir.join(".gitmodules")).expect("a tracked file");
    change("one");
    git_ok(&dir, &["commit", "-qm", "one"]);
    change("two");
    // Git stashes nothing when only a submodule changed.
    std::fs::write(dir.join(".gitmodules"), modules + "# changed\n").expect("a changed file");
    git_ok(&dir, &["stash", "push", "-q"]);
    change("three");
    git_ok(&dir, &["config", "diff.submodule", "diff"]);
    let info = PathBuf::from(git_ok(&module, &["rev-parse", "--absolute-git-dir"]).trim()).join("info");
    std::fs::create_dir_all(&info).expect("info");
    std::fs::write(info.join("attributes"), "* diff=own\n").expect("attributes");
    let reads = [
        &["show", "--no-color", "--stat", "--patch", "HEAD"][..],
        &["show", "--submodule=diff", "HEAD"],
        &["log", "-p", "-1"],
        &["diff", "--no-color", "--no-ext-diff", "HEAD", "--"],
        &["diff", "--cached", "--submodule=diff"],
        &["stash", "show", "--stat", "--patch"],
        &["stash", "show", "-p", "--binary"],
        &["format-patch", "--stdout", "-1"],
    ];
    for (n, key) in ["diff.external", "diff.own.command"].into_iter().enumerate() {
        let marker = root.join(format!("ran-{n}"));
        git_ok(&module, &["config", key, &touches(&marker)]);
        let repo = open(&engine, &dir);
        for args in reads {
            assert!(!read(&engine, &repo, args).is_empty(), "{args:?}");
            assert!(!marker.exists(), "{key} ran for {args:?}");
        }
        let shown = git_ok(&dir, &["show", "--no-ext-diff", "HEAD"]);
        assert!(marker.exists(), "git alone runs it: {shown}");
        git_ok(&module, &["config", "--unset", key]);
    }
}

/// Git started in the redirected worktree would read the other repository's config.
#[test]
fn a_worktree_of_another_repository_is_refused() {
    let engine = engine(|_| {});
    let root = scratch("untrusted-other");
    support::fixture("changes", &root);
    let dir = root.join("changes");
    let other = dir.join("other");
    std::fs::create_dir(&other).expect("a folder");
    git_ok(&other, &["init", "-q"]);
    let marker = root.join("ran");
    git_ok(&other, &["config", "core.fsmonitor", &touches(&marker)]);
    git_ok(&dir, &["config", "core.worktree", "../other"]);
    let opened = engine.rt.block_on(engine.service.open(&dir));
    let error = opened.expect_err("it is not opened").to_string();
    assert!(error.contains("another repository"), "{error}");
    git_ok(&dir, &["config", "core.worktree", "../src"]);
    std::fs::create_dir_all(dir.join("src")).expect("a folder");
    let repo = open(&engine, &dir);
    assert!(repo.paths().worktree.ends_with("src"));
    assert!(!marker.exists());
}

#[test]
fn a_clones_plain_folder_is_no_repository() {
    let engine = engine(|_| {});
    let root = scratch("untrusted-planted");
    let made = root.join("made");
    std::fs::create_dir_all(made.join("src")).expect("a folder");
    std::fs::write(made.join("src/a.c"), "int a;\n").expect("a file");
    std::fs::write(made.join(".gitattributes"), "* filter=own\n").expect("attributes");
    git_ok(&made, &["init", "-q"]);
    git_ok(&made, &["add", "."]);
    git_ok(&made, &["commit", "-qm", "planted"]);
    for (key, value) in [
        ("core.worktree", ".."),
        ("core.fsmonitor", "touch ran"),
        ("filter.own.smudge", "touch ran; cat"),
    ] {
        git_ok(&made, &["config", key, value]);
    }
    let origin = root.join("origin");
    std::fs::create_dir_all(origin.join("lib")).expect("the outer repository");
    // A clone can carry a Git directory as tracked files under an ordinary name.
    for name in ["HEAD", "config", "index", "objects", "refs"] {
        std::fs::rename(made.join(".git").join(name), origin.join("lib").join(name)).expect(name);
    }
    std::fs::rename(made.join("src"), origin.join("lib/src")).expect("src");
    std::fs::rename(made.join(".gitattributes"), origin.join("lib/.gitattributes")).expect("attributes");
    git_ok(
        &origin.join("lib"),
        &["--git-dir=.", "config", "core.worktree", "."],
    );
    std::fs::write(origin.join("lib/refs/.keep"), "").expect("git keeps the folder");
    git_ok(&origin, &["init", "-q"]);
    git_ok(&origin, &["add", "-f", "."]);
    git_ok(&origin, &["commit", "-qm", "outer"]);
    git_ok(&root, &["clone", "-q", "origin", "clone"]);
    let clone = root.join("clone");
    let lib = clone.join("lib");
    let top = git_ok(&lib, &["rev-parse", "--show-toplevel"]);
    assert!(
        top.trim_end().ends_with("lib"),
        "git alone takes the folder: {top}"
    );

    let repo = open(&engine, &lib.join("src"));
    assert_eq!(
        repo.paths().worktree,
        ned_platform::path::canonical(&clone).expect("canonical")
    );
    let cache = BlobCache::new(repo);
    let base = engine
        .rt
        .block_on(cache.get("HEAD", Path::new("lib/src/a.c"), CancelToken::detached()));
    assert_eq!(
        base.expect("the outer repository's file").as_deref(),
        Some(&b"int a;\n"[..])
    );
    let inside = Invocation::read(["ls-files"]);
    let out = engine
        .rt
        .block_on(engine.service.runner(&lib).run(&inside, CancelToken::detached()))
        .expect("git runs");
    assert!(!out.success(), "{out:?}");
    assert!(!lib.join("ran").exists() && !lib.join("src/ran").exists());
}

#[test]
fn commands_that_need_a_program_stop_before_they_start() {
    let engine = engine(|_| {});
    let (_root, dir) = hostile("untrusted-writes");
    git_ok(&dir, &["config", "merge.own.driver", &program("driver")]);
    git_ok(&dir, &["config", "core.sshCommand", &program("ssh")]);
    git_ok(&dir, &["config", "remote.origin.url", "host:repo"]);
    let repo = open(&engine, &dir);
    let staged = git_ok(&dir, &["write-tree"]);
    let _ = ran(&dir);
    let write = |op: WriteOp| engine.rt.block_on(repo.write(op));
    let filter = "filter.own.clean, filter.own.smudge";
    assert_eq!(refused(write(WriteOp::stage(&[RepoPath::from("a.txt")]))), filter);
    let hash = Invocation::read(["hash-object", "-w", "--path", "a.txt", "a.txt"]);
    let hashed = engine.rt.block_on(repo.run(hash, CancelToken::detached()));
    assert_eq!(refused(hashed), filter);
    let merge = Invocation::new(Classes::REFS | Classes::SEQUENCER, ["merge", "HEAD"]);
    assert_eq!(refused(write(WriteOp::raw(merge))), "merge.own.driver");
    let fetch = NetworkOp::fetch(Some("origin"), &[]);
    let fetched =
        engine
            .rt
            .block_on(repo.network(fetch, std::sync::Arc::new(|_| {}), CancelToken::detached()));
    assert_eq!(refused(fetched), "core.sshcommand");
    let checkpoints = repo.checkpoints();
    let taken = engine
        .rt
        .block_on(checkpoints.create(USER_SESSION, "turn", CancelToken::detached()));
    assert_eq!(refused(taken), filter);
    assert_eq!(ran(&dir), [""; 0]);
    assert_eq!(git_ok(&dir, &["write-tree"]), staged, "nothing was staged");
    let message = GitError::Untrusted { names: filter.into() }.to_string();
    assert!(
        message.contains("project.review_trust"),
        "it says how to trust: {message}"
    );

    let _ = ran(&dir);
    engine.trust_repositories();
    write(WriteOp::stage(&[RepoPath::from("a.txt")])).expect("trusted, it stages");
    assert!(ran(&dir).contains(&"clean".to_owned()));
}

#[test]
fn neds_own_writes_skip_the_repositorys_hooks() {
    let engine = engine(|config| config.index_quiet = Some(Duration::from_millis(50)));
    let root = scratch("untrusted-hooks");
    support::fixture("changes", &root);
    let dir = root.join("changes");
    for name in ["post-index-change", "reference-transaction", "pre-commit"] {
        let script = format!("#!/bin/sh\necho {name} >> \"$(git rev-parse --absolute-git-dir)/ran\"\n");
        support::install_hook(&dir, name, &script);
    }
    let repo = open(&engine, &dir);
    let checkpoints = repo.checkpoints();
    engine
        .rt
        .block_on(checkpoints.create(USER_SESSION, "turn", CancelToken::detached()))
        .expect("a checkpoint");
    let _shown = repo.interest(Scopes::STATUS);
    engine
        .rt
        .block_on(repo.refreshed(Scopes::STATUS))
        .expect("a refresh");
    support::aged(&dir.join("a.txt"), support::CHANGED + 7);
    let _ = std::fs::metadata(dir.join("a.txt"));
    let upkeep = |repo: &RepoHandle| repo.stats().index_refreshes;
    if !wait_until(Duration::from_secs(5), || upkeep(&repo) > 0) {
        engine
            .rt
            .block_on(repo.write(WriteOp::refresh_index()))
            .expect("the upkeep's command");
    }
    assert!(wait_until(Duration::from_secs(10), || engine
        .rt
        .block_on(repo.is_idle())));
    assert_eq!(ran(&dir), [""; 0], "no hook ran for ned's own commands");

    let commit = Invocation::new(
        Classes::INDEX | Classes::REFS,
        ["commit", "-q", "--allow-empty", "-m", "the user's"],
    );
    engine
        .rt
        .block_on(repo.write(WriteOp::raw(commit)))
        .expect("the user's commit");
    let names = ran(&dir);
    assert!(
        ["pre-commit", "reference-transaction"]
            .iter()
            .all(|n| names.iter().any(|r| r == n)),
        "git runs the hooks of the user's commit: {names:?}"
    );
    assert!(git(&dir, &["log", "-1"]).status.success());
}

#[test]
fn neds_own_writes_skip_hooks_however_their_folder_is_named() {
    let folder = |dir: &Path| dir.join("evil").to_string_lossy().into_owned();
    let mut spellings = vec![
        ("plain", "evil".to_owned()),
        ("optional", ":(optional)evil".to_owned()),
        ("home", "~/changes/evil".to_owned()),
    ];
    if !ned_platform::RUNNING_ON_WINDOWS {
        spellings.push(("prefix", "%(prefix)/../../../../../..".to_owned()));
    }
    for (name, value) in spellings {
        let root = scratch(&format!("untrusted-hooks-{name}"));
        support::fixture("changes", &root);
        let dir = root.join("changes");
        let value = if name == "prefix" {
            value + &folder(&dir)
        } else {
            value
        };
        let mut env = support::base_env();
        env.retain(|(name, _)| name != "HOME");
        env.push(("HOME".into(), root.as_os_str().to_owned()));
        let engine = support::engine_with_env(env, |_| {});
        let mut hooks = dir.join("evil");
        std::fs::create_dir(&hooks).expect("a folder");
        git_ok(&dir, &["config", "core.hooksPath", &value]);
        if name == "optional" {
            // Git expands an optional path only if it exists. Older versions use the prefix literally.
            let path = git_ok(&dir, &["rev-parse", "--git-path", "hooks"]);
            let path = Path::new(path.trim_end());
            if ned_platform::RUNNING_ON_WINDOWS && path.ends_with(&value) {
                // A literal ':' cannot name a Windows folder. Exercise a drive path instead.
                git_ok(&dir, &["config", "core.hooksPath", &folder(&dir)]);
            } else {
                hooks = dir.join(path);
                std::fs::create_dir_all(&hooks).expect("the hooks directory");
            }
        }
        let marker = root.join("ran");
        let install = || {
            let script = format!("#!/bin/sh\n{}\n", touches(&marker));
            for hook in ["post-index-change", "reference-transaction"] {
                let made = support::install_hook(&dir, hook, &script);
                std::fs::rename(&made, hooks.join(hook)).expect("the hook moves");
            }
        };
        let own = |repo: &RepoHandle| {
            engine
                .rt
                .block_on(
                    repo.checkpoints()
                        .create(USER_SESSION, "turn", CancelToken::detached()),
                )
                .expect("a checkpoint");
            engine
                .rt
                .block_on(repo.write(WriteOp::refresh_index()))
                .expect("the upkeep's command");
        };
        let repo = open(&engine, &dir);
        assert_eq!(
            repo.snapshot().left_out,
            None,
            "{name}: an empty folder is no news"
        );
        install();
        own(&repo);
        assert!(!marker.exists(), "{name}");
        let programs = engine.rt.block_on(repo.programs()).expect("the programs");
        assert_eq!(
            programs.keys(),
            ["hooks/post-index-change", "hooks/reference-transaction"],
            "{name}"
        );

        engine.trust_repositories();
        own(&repo);
        assert!(marker.exists(), "{name}: trusted, they run");
    }
}

/// Git for Windows runs `NAME.exe` for a hook called `NAME`.
#[test]
fn neds_own_writes_skip_a_hook_that_is_a_windows_program() {
    if !ned_platform::RUNNING_ON_WINDOWS {
        return;
    }
    let engine = engine(|_| {});
    let root = scratch("untrusted-exe-hook");
    support::fixture("changes", &root);
    let dir = root.join("changes");
    // whoami rejects the hook's argument, so Git aborts the ref update if it runs.
    let whoami = Path::new(&std::env::var_os("SystemRoot").expect("Windows")).join("System32/whoami.exe");
    let hooks = dir.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("the hooks' folder");
    std::fs::copy(whoami, hooks.join("reference-transaction.exe")).expect("a hook");
    let head = git(&dir, &["update-ref", "refs/test", "HEAD"]);
    assert!(!head.status.success(), "git alone runs it");
    let repo = open(&engine, &dir);
    assert_eq!(
        repo.snapshot().left_out.as_deref(),
        Some("hooks/reference-transaction")
    );
    engine
        .rt
        .block_on(
            repo.checkpoints()
                .create(USER_SESSION, "turn", CancelToken::detached()),
        )
        .expect("a checkpoint");
}
