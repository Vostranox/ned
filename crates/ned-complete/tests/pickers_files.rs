// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the fixtures are made with git and the file system on the test's thread, not the core's"
)]

mod pickers {
    mod files {
        use std::cell::RefCell;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use std::rc::Rc;
        use std::time::Duration;

        use ned_app::headless::{Harness, HarnessOpts};
        use ned_base::CancelToken;

        const GITCONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/data/git/gitconfig");

        /// Ignore host Git settings and allow file transport for the fixture's local submodule.
        fn git(dir: &Path, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(["-c", "protocol.file.allow=always"])
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", GITCONFIG)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Research Bot")
                .env("GIT_AUTHOR_EMAIL", "research@example.invalid")
                .env("GIT_COMMITTER_NAME", "Research Bot")
                .env("GIT_COMMITTER_EMAIL", "research@example.invalid")
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        }

        fn have_git() -> bool {
            Command::new("git")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        }

        fn write(dir: &Path, files: &[(&str, &str)]) {
            for (path, text) in files {
                let path = dir.join(path);
                std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
                std::fs::write(path, text).expect("written");
            }
        }

        fn harness() -> Harness {
            Harness::new(HarnessOpts {
                services: ned_app::headless::ext::services("pickers"),
                ..HarnessOpts::default()
            })
            .expect("the harness starts")
        }

        fn repository(base: &Path) -> PathBuf {
            let sub = base.join("subsrc");
            std::fs::create_dir_all(&sub).expect("dirs");
            git(&sub, &["init", "-q"]);
            write(&sub, &[("inner.txt", "inner\n"), ("deep/more.txt", "more\n")]);
            git(&sub, &["add", "."]);
            git(&sub, &["commit", "-q", "-m", "sub"]);
            let repo = base.join("repo");
            std::fs::create_dir_all(&repo).expect("dirs");
            git(&repo, &["init", "-q"]);
            write(
                &repo,
                &[
                    (".gitignore", "target/\n*.log\n"),
                    ("a.txt", "a\n"),
                    ("src/b.rs", "b\n"),
                    ("kept.log", "tracked although ignored\n"),
                ],
            );
            git(&repo, &["add", ".gitignore", "a.txt", "src/b.rs"]);
            git(&repo, &["add", "-f", "kept.log"]);
            git(&repo, &["submodule", "add", "-q", "../subsrc", "sub"]);
            git(&repo, &["commit", "-q", "-m", "repo"]);
            write(
                &repo,
                &[
                    ("new.txt", "untracked\n"),
                    ("target/out.o", "ignored\n"),
                    ("debug.log", "ignored\n"),
                ],
            );
            repo
        }

        /// Git lists the submodule itself. The picker lists its files under that path.
        fn expected(repo: &Path, modules: &[&str]) -> Vec<String> {
            let listing = |dir: &Path| -> Vec<String> {
                git(dir, &["ls-files", "-z", "-c", "-o", "--exclude-standard"])
                    .split('\0')
                    .filter(|f| !f.is_empty())
                    .map(str::to_owned)
                    .collect()
            };
            let mut files: Vec<String> = listing(repo)
                .into_iter()
                .filter(|f| !modules.contains(&f.as_str()))
                .collect();
            for module in modules {
                files.extend(
                    listing(&repo.join(module))
                        .into_iter()
                        .map(|f| format!("{module}/{f}")),
                );
            }
            files.sort();
            files
        }

        const LIMIT: Duration = Duration::from_secs(20);

        fn listed(h: &mut Harness, root: &Path) -> Vec<String> {
            let root = root.to_path_buf();
            let slot: Rc<RefCell<Option<Vec<String>>>> = Rc::new(RefCell::new(None));
            let out = Rc::clone(&slot);
            h.run("test.files", move |core| async move {
                let files = ned_complete::pickers::files::project_files(
                    &core,
                    &root,
                    false,
                    &CancelToken::detached(),
                )
                .await
                .expect("listed");
                let names = files.iter().map(|p| ned_platform::path::shown(p).into_owned());
                *out.borrow_mut() = Some(names.collect());
            });
            h.wait_for(|_| slot.borrow().is_some(), LIMIT)
                .expect("git answers");
            let mut files = slot.borrow_mut().take().expect("listed");
            files.sort();
            files
        }

        #[test]
        fn cancelling_a_listing_stops_repository_discovery() {
            let mut h = harness();
            let root = h.path("incomplete");
            write(&root, &[(".git", "unreadable repository marker")]);
            let result = h.run("test.files", move |core| async move {
                let cancel = CancelToken::detached();
                cancel.cancel();
                ned_complete::pickers::files::project_files(&core, &root, false, &cancel).await
            });
            assert!(
                matches!(result, Some(Err(ned_core::CmdError::Cancelled))),
                "{result:?}"
            );
        }

        #[test]
        fn project_files_are_what_git_lists_with_the_submodules_merged() {
            if !have_git() {
                eprintln!("git is not installed: skipped");
                return;
            }
            let mut h = harness();
            let repo = repository(&h.path(""));
            let want = expected(&repo, &["sub"]);
            assert!(want.contains(&"kept.log".to_owned()) && want.contains(&"new.txt".to_owned()));
            assert!(!want.iter().any(|f| f == "debug.log" || f.starts_with("target/")));
            assert!(want.contains(&"sub/deep/more.txt".to_owned()), "{want:?}");
            assert_eq!(listed(&mut h, &repo), want);
        }

        #[test]
        fn a_sparse_checkout_lists_its_index_as_git_does() {
            if !have_git() {
                eprintln!("git is not installed: skipped");
                return;
            }
            let mut h = harness();
            let repo = h.path("sparse");
            std::fs::create_dir_all(&repo).expect("dirs");
            git(&repo, &["init", "-q"]);
            write(
                &repo,
                &[("in/x.txt", "x\n"), ("out/y.txt", "y\n"), ("top.txt", "t\n")],
            );
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-q", "-m", "all"]);
            git(&repo, &["sparse-checkout", "set", "--cone", "in"]);
            assert!(!repo.join("out/y.txt").exists(), "out of the cone");
            assert_eq!(listed(&mut h, &repo), expected(&repo, &[]));
        }

        #[test]
        fn an_uninitialized_submodule_adds_no_files() {
            if !have_git() {
                eprintln!("git is not installed: skipped");
                return;
            }
            let mut h = harness();
            let base = h.path("");
            let repo = repository(&base);
            git(&base, &["clone", "-q", repo.to_str().expect("UTF-8"), "clone"]);
            let clone = base.join("clone");
            assert!(
                clone.join("sub").is_dir() && !clone.join("sub/.git").exists(),
                "not checked out"
            );
            let want: Vec<String> = expected(&clone, &[]).into_iter().filter(|f| f != "sub").collect();
            let files = listed(&mut h, &clone);
            assert!(!files.iter().any(|f| f.starts_with("sub/")), "{files:?}");
            assert_eq!(files, want);
        }
    }
}
