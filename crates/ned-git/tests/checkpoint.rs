// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Checkpoint and restore must preserve the user's index, unrelated files and other sessions' history.
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

mod checkpoint {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use ned_base::CancelToken;
    use ned_git::checkpoint::{Capture, Checkpoints, Retention};
    use ned_git::{GitError, RepoHandle};

    use crate::support::{Engine, Scratch, engine, git_ok, scratch};

    fn repository(name: &str) -> Scratch {
        let root = scratch(name).subdir("repo");
        std::fs::create_dir_all(&root).expect("the repository");
        git_ok(&root, &["init", "-q", "-b", "main"]);
        for (file, text) in [
            ("a.txt", "a1\na2\na3\n"),
            ("b.txt", "b1\n"),
            ("u.txt", "u1\nu2\n"),
        ] {
            std::fs::write(root.join(file), text).expect("a file");
        }
        git_ok(&root, &["add", "-A"]);
        git_ok(&root, &["commit", "-q", "-m", "Initial"]);
        root
    }

    fn open(engine: &Engine, root: &Path) -> Checkpoints {
        let repo: RepoHandle = engine
            .rt
            .block_on(engine.service.open(root))
            .expect("the repository opens");
        repo.checkpoints()
    }

    fn create(
        engine: &Engine,
        c: &Checkpoints,
        session: &str,
        label: &str,
    ) -> ned_git::checkpoint::Checkpoint {
        engine
            .rt
            .block_on(c.create(session, label, CancelToken::detached()))
            .expect("the checkpoint is taken")
    }

    fn write(root: &Path, file: &str, text: &str) {
        std::fs::write(root.join(file), text).expect("written");
    }

    #[test]
    fn a_large_restore_of_one_rename_endpoint_leaves_the_other_alone() {
        let engine = engine(|_| {});
        for (endpoint, filter) in [
            ("a.txt", "plain"),
            ("moved", "plain"),
            ("a.txt", "line\nbreak"),
            ("moved", "line\nbreak"),
        ] {
            let root = repository(&format!("ckpt-only-{endpoint}-{}", filter.len()));
            let checkpoints = open(&engine, &root);
            let before = create(&engine, &checkpoints, "rename", "before");
            std::fs::rename(root.join("a.txt"), root.join("moved")).expect("rename");
            let mut paths = vec![root.join(endpoint), PathBuf::from(filter)];
            paths.extend((0..500).map(|n| PathBuf::from(format!("{n:080}"))));
            engine
                .rt
                .block_on(checkpoints.reverse_apply(&before.at, &paths, CancelToken::detached()))
                .expect("restore");
            for file in ["a.txt", "moved"] {
                assert_eq!(
                    root.join(file).exists(),
                    endpoint == "a.txt",
                    "selected {endpoint}, checked {file}"
                );
            }
        }
    }

    #[test]
    fn a_large_selection_keeps_one_rename_and_one_patch_per_file() {
        let engine = engine(|_| {});
        let root = repository("ckpt-many");
        let c = open(&engine, &root);
        let before = create(&engine, &c, "rename", "before");
        std::fs::create_dir(root.join("src")).expect("directory");
        std::fs::rename(root.join("a.txt"), root.join("src/new.txt")).expect("rename");
        write(&root, "src/extra", "extra\n");
        write(&root, "u.txt", "unrelated\n");
        let mut paths = vec![PathBuf::from("a.txt"), root.join("src/extra")];
        paths.extend((0..500).map(|n| PathBuf::from(format!("{n:080}"))));
        paths.push(PathBuf::from("src"));
        let diff = engine
            .rt
            .block_on(c.diff_paths(&before.at, &paths, CancelToken::detached()))
            .expect("diff");
        assert_eq!(diff.files.len(), 2);
        assert!(
            diff.files
                .iter()
                .any(|f| f.orig.as_ref().is_some_and(|p| p.as_bytes() == b"a.txt"))
        );
        let saved = create(&engine, &c, "rename", "before restore");
        engine
            .rt
            .block_on(c.reverse_apply_diff(&diff, &saved.commit))
            .expect("undo");
        assert!(root.join("a.txt").exists() && !root.join("src/extra").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("u.txt")).expect("u"),
            "unrelated\n"
        );
    }

    #[test]
    fn a_restore_cannot_move_a_replacement_that_arrived_after_the_undo_checkpoint() {
        let engine = engine(|_| {});
        let root = repository("ckpt-restore-moved");
        let c = open(&engine, &root);
        let base = create(&engine, &c, "rename", "before");
        std::fs::rename(root.join("a.txt"), root.join("moved.txt")).expect("rename");
        let saved = create(&engine, &c, "rename", "before restore");
        let diff = engine
            .rt
            .block_on(c.restore_diff(
                "rename",
                &base.commit,
                &saved.commit,
                &[],
                CancelToken::detached(),
            ))
            .expect("diff");
        assert_eq!(diff.files[0].status, ned_git::parse::diff::FileStatus::Renamed);
        write(&root, "moved.txt", "new work\n");
        let result = engine.rt.block_on(c.reverse_apply_diff(&diff, &saved.commit));
        assert!(matches!(result, Err(GitError::Changed(_))), "{result:?}");
        assert_eq!(std::fs::read(root.join("moved.txt")).unwrap(), b"new work\n");
        assert!(!root.join("a.txt").exists());
        write(&root, "moved.txt", "a1\na2\na3\n");
        write(&root, "b.txt", "unrelated\n");
        engine
            .rt
            .block_on(c.reverse_apply_diff(&diff, &saved.commit))
            .expect("restore");
        assert_eq!(std::fs::read(root.join("a.txt")).unwrap(), b"a1\na2\na3\n");
        assert_eq!(std::fs::read(root.join("b.txt")).unwrap(), b"unrelated\n");
    }

    #[test]
    fn a_patch_holds_the_files_text_whatever_a_textconv_driver_shows() {
        let engine = engine(|_| {});
        engine.trust_repositories();
        let root = repository("ckpt-textconv");
        git_ok(&root, &["config", "diff.lower.textconv", "tr A-Z a-z <"]);
        std::fs::write(root.join(".git/info/attributes"), "a.txt diff=lower\n").expect("attributes");
        let c = open(&engine, &root);
        let before = create(&engine, &c, "textconv", "before");
        write(&root, "a.txt", "UPPER\n");
        let few = vec![PathBuf::from("a.txt")];
        // So many that `git diff` reads them on stdin.
        let mut many = few.clone();
        many.extend((0..500).map(|n| PathBuf::from(format!("{n:080}"))));
        for paths in [few, many] {
            let diff = engine
                .rt
                .block_on(c.diff_paths(&before.at, &paths, CancelToken::detached()))
                .expect("diff");
            let raw = String::from_utf8_lossy(diff.files[0].raw()).into_owned();
            assert!(raw.contains("+UPPER"), "{} paths: {raw}", paths.len());
        }
    }

    #[test]
    fn a_snapshot_holds_untracked_and_deleted_files_and_touches_nothing() {
        let engine = engine(|_| {});
        let root = repository("ckpt-snapshot");
        write(&root, "a.txt", "a1\nA2\na3\n");
        std::fs::remove_file(root.join("b.txt")).expect("removed");
        write(&root, "new.txt", "new\n");
        write(&root, "u.txt", "u1\nU2\n");
        git_ok(&root, &["add", "u.txt"]);
        let status = git_ok(&root, &["status", "--porcelain"]);
        let index = std::fs::read(root.join(".git/index")).expect("the index");
        let c = open(&engine, &root);
        let taken = create(&engine, &c, "claude:auth fix", "fix the token refresh\nand more");
        assert_eq!(taken.at.n, 1);
        assert_eq!(&*taken.at.session, "claude:auth fix");
        assert!(taken.at.refname().ends_with("/claude%3Aauth%20fix/1"));
        assert_eq!(&*taken.label, "fix the token refresh");
        assert_eq!(taken.at.worktree, c.worktree_name());
        assert_eq!(
            git_ok(&root, &["rev-parse", &taken.at.refname()]).trim(),
            &*taken.commit
        );
        let files = git_ok(&root, &["ls-tree", "-r", "--name-only", &taken.commit]);
        assert_eq!(files, "a.txt\nnew.txt\nu.txt\n");
        let a = git_ok(&root, &["show", &format!("{}:a.txt", taken.commit)]);
        assert_eq!(a, "a1\nA2\na3\n");
        let parent = git_ok(&root, &["rev-parse", &format!("{}^", taken.commit)]);
        assert_eq!(parent, git_ok(&root, &["rev-parse", "HEAD"]));
        let subject = git_ok(&root, &["log", "-1", "--format=%s %an", &taken.commit]);
        assert_eq!(subject.trim(), "ned checkpoint: fix the token refresh ned");
        assert_eq!(
            git_ok(&root, &["status", "--porcelain"]),
            status,
            "the worktree is as it was"
        );
        assert_eq!(
            std::fs::read(root.join(".git/index")).expect("the index"),
            index,
            "the index is untouched"
        );
        let leftovers: Vec<_> = std::fs::read_dir(root.join(".git"))
            .expect("the git directory")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("ned-ckpt-index"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary indexes are removed: {leftovers:?}"
        );
    }

    #[test]
    fn an_unchanged_worktree_keeps_the_newest_checkpoint() {
        let engine = engine(|_| {});
        let root = repository("ckpt-unchanged");
        let c = open(&engine, &root);
        let first = engine
            .rt
            .block_on(c.create_named("s", Some("repo agent"), "one", CancelToken::detached()))
            .expect("the named checkpoint");
        let again = create(&engine, &c, "s", "two");
        assert_eq!(again, first, "nothing changed: the same checkpoint");
        write(&root, "a.txt", "changed\n");
        let second = create(&engine, &c, "s", "three");
        assert_eq!(second.at.n, 2);
        assert_eq!(second.owner.as_deref(), Some("repo agent"));
        let other = create(&engine, &c, "t", "other session");
        assert_eq!(other.at.n, 1, "numbers count per session");
        let listed = engine.rt.block_on(c.list(Some("s"))).expect("listed");
        let numbers: Vec<u32> = listed.iter().map(|l| l.at.n).collect();
        assert_eq!(numbers, [2, 1], "newest first");
        assert_eq!(&*listed[0].label, "three");
        assert_eq!(listed[0].owner, first.owner);
        assert_eq!(listed[0].created, second.created);
        let all = engine.rt.block_on(c.list(None)).expect("listed");
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn sessions_whose_names_differ_in_punctuation_keep_separate_histories() {
        let engine = engine(|_| {});
        let root = repository("ckpt-punctuation");
        let c = open(&engine, &root);
        let ids = ["a:b", "a_b", "a/b", "a%3Ab", ".a..b.lock", "é\nb"];
        for (at, id) in ids.iter().enumerate() {
            write(&root, "a.txt", &format!("{at}\n"));
            assert_eq!(create(&engine, &c, id, id.trim()).at.n, 1, "{id:?}");
        }
        for (at, id) in ids.iter().enumerate() {
            let listed = engine.rt.block_on(c.list(Some(id))).expect("listed");
            assert_eq!(listed.len(), 1, "{id:?}: {listed:?}");
            assert_eq!(&*listed[0].at.session, *id);
            assert_eq!(listed[0].at, c.reference(id, 1));
            let text = git_ok(&root, &["show", &format!("{}:a.txt", listed[0].at.refname())]);
            assert_eq!(text, format!("{at}\n"), "{id:?}");
        }
        let all = engine.rt.block_on(c.list(None)).expect("listed");
        assert_eq!(all.len(), ids.len());
        engine
            .rt
            .block_on(c.reverse_apply(&c.reference("a:b", 1), &[], CancelToken::detached()))
            .expect("restored");
        let restored = std::fs::read_to_string(root.join("a.txt")).expect("a.txt");
        assert_eq!(restored, "0\n", "the state of `a:b`, not of `a_b`");
    }

    #[test]
    fn a_session_id_too_long_for_a_ref_name_is_refused_by_name() {
        let engine = engine(|_| {});
        let root = repository("ckpt-long-session");
        let c = open(&engine, &root);
        // Each of these characters takes nine bytes in the ref name, which holds 255.
        // Git for Windows stores no ref whose whole path is over 260 characters, so less fits there.
        let fits = "\u{3042}".repeat(if ned_platform::RUNNING_ON_WINDOWS { 1 } else { 28 });
        assert_eq!(create(&engine, &c, &fits, "turn").at.session.as_ref(), fits);
        let err = engine
            .rt
            .block_on(c.create(&"\u{3042}".repeat(29), "turn", CancelToken::detached()))
            .expect_err("too long");
        assert_eq!(
            err.to_string(),
            "the session id is too long to keep checkpoints under"
        );
        assert_eq!(engine.rt.block_on(c.list(None)).expect("listed").len(), 1);
    }

    #[test]
    fn a_checkpoint_removes_old_index_copies_and_keeps_everything_else() {
        let engine = engine(|_| {});
        let root = repository("ckpt-stale-index");
        let git = root.join(".git");
        let entry = |name: &str| git.join(format!("ned-ckpt-index.{name}"));
        // The random suffix models an index copy left by a remote client.
        for name in ["12.1", "aB3xY9qz", "12.2", "12.3", "backup"] {
            std::fs::create_dir(entry(name)).expect("a directory");
            write(&entry(name), "index", "partial");
            write(&entry(name), "index.lock", "");
        }
        write(&entry("12.3"), "notes", "not ned's");
        // A file can inherit the index's timestamp, so age alone cannot identify a stale copy.
        std::fs::write(entry("12.0"), "a copy").expect("a file");
        let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        for name in ["12.1", "aB3xY9qz", "12.3", "backup", "12.0"] {
            ned_platform::test_tools::set_modified(&entry(name), old).expect("an old date");
        }
        let c = open(&engine, &root);
        create(&engine, &c, "s", "turn");
        let left: Vec<&str> = ["12.0", "12.1", "12.2", "12.3", "aB3xY9qz", "backup"]
            .into_iter()
            .filter(|name| entry(name).exists())
            .collect();
        assert_eq!(left, ["12.0", "12.2", "12.3", "backup"]);
        for name in ["12.2", "backup"] {
            assert!(entry(name).join("index").exists(), "{name}");
            assert!(entry(name).join("index.lock").exists(), "{name}");
        }
        assert!(entry("12.3").join("notes").exists());
    }

    #[test]
    fn putting_files_back_leaves_the_other_changes_alone() {
        let engine = engine(|_| {});
        let root = repository("ckpt-restore");
        write(&root, "u.txt", "u1\nuser's own change\n");
        write(&root, "mine.txt", "the user's untracked file\n");
        let c = open(&engine, &root);
        let at = create(&engine, &c, "s", "before the agent").at;
        write(&root, "a.txt", "a1\nagent\na3\n");
        write(&root, "agent_new.txt", "made by the agent\n");
        std::fs::remove_file(root.join("b.txt")).expect("removed");
        write(&root, "u.txt", "u1\nuser's own change\nand the agent's\n");
        let paths = [
            PathBuf::from("a.txt"),
            root.join("agent_new.txt"),
            PathBuf::from("b.txt"),
        ];
        engine
            .rt
            .block_on(c.reverse_apply(&at, &paths, CancelToken::detached()))
            .expect("put back");
        let read = |f: &str| std::fs::read_to_string(root.join(f)).ok();
        assert_eq!(read("a.txt").as_deref(), Some("a1\na2\na3\n"));
        assert_eq!(read("agent_new.txt"), None, "a file made since is deleted");
        assert_eq!(
            read("b.txt").as_deref(),
            Some("b1\n"),
            "a deleted file comes back"
        );
        assert_eq!(
            read("u.txt").as_deref(),
            Some("u1\nuser's own change\nand the agent's\n"),
            "a file not named stays"
        );
        assert_eq!(read("mine.txt").as_deref(), Some("the user's untracked file\n"));
        let nothing = engine
            .rt
            .block_on(c.reverse_apply(&at, &paths, CancelToken::detached()))
            .expect("nothing to put back");
        assert!(nothing.output.success());
        engine
            .rt
            .block_on(c.reverse_apply(&at, &[], CancelToken::detached()))
            .expect("everything put back");
        assert_eq!(read("u.txt").as_deref(), Some("u1\nuser's own change\n"));
    }

    #[test]
    fn revealing_a_different_file_at_a_previously_visible_name_cannot_remove_it() {
        let engine = engine(|_| {});
        let root = repository("ckpt-reuse");
        let c = open(&engine, &root);
        let base = create(&engine, &c, "s", "base");
        write(&root, "notes.txt", "generated\n");
        create(&engine, &c, "s", "visible");
        write(&root, ".gitignore", "notes.txt\n");
        write(&root, "replacement", "personal\n");
        std::fs::rename(root.join("replacement"), root.join("notes.txt")).unwrap();
        create(&engine, &c, "s", "ignored");
        write(&root, ".gitignore", "*.tmp\n");
        engine
            .rt
            .block_on(c.reverse_apply(&base.at, &[], CancelToken::detached()))
            .unwrap();
        assert_eq!(std::fs::read(root.join("notes.txt")).unwrap(), b"personal\n");
    }

    #[test]
    fn a_remaining_ignored_link_does_not_split_a_visible_rename() {
        let engine = engine(|_| {});
        let root = repository("ckpt-alias");
        let c = open(&engine, &root);
        write(&root, ".gitignore", "*.bak\n");
        std::fs::hard_link(root.join("a.txt"), root.join("a.bak")).unwrap();
        let base = create(&engine, &c, "s", "base");
        std::fs::rename(root.join("a.txt"), root.join("moved.txt")).unwrap();
        let diff = engine
            .rt
            .block_on(c.diff_since(&base.at, CancelToken::detached()))
            .unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].status, ned_git::parse::diff::FileStatus::Renamed);
        let saved = create(&engine, &c, "s", "before restore");
        engine
            .rt
            .block_on(c.reverse_apply_diff(&diff, &saved.commit))
            .unwrap();
        assert!(root.join("a.txt").exists() && !root.join("moved.txt").exists());
        assert_eq!(std::fs::read(root.join("a.bak")).unwrap(), b"a1\na2\na3\n");
    }

    #[test]
    fn a_small_private_patch_can_return_more_than_the_command_output_limit() {
        use ned_git::parse::quoted_path::RepoPath;
        use std::io::Write;

        let engine = engine(|_| {});
        let root = repository("ckpt-big");
        let c = open(&engine, &root);
        write(&root, ".gitattributes", "big -text\n");
        let mut file = std::fs::File::create(root.join("big")).unwrap();
        file.write_all(b"new\na\nb\nc\n").unwrap();
        let line = format!("{}\n", "x".repeat(8191));
        for _ in 0..(ned_git::cli::OUTPUT_LIMIT / line.len()) {
            file.write_all(line.as_bytes()).unwrap();
        }
        drop(file);
        let oid = git_ok(&root, &["hash-object", "-w", "big"]);
        let patch = "diff --git big big\n--- big\n+++ big\n@@ -1,4 +1,4 @@\n-old\n+new\n a\n b\n c\n";
        let result = engine
            .rt
            .block_on(c.patched_contents(&RepoPath::from("big"), oid.trim(), 0o600, patch.into(), true))
            .unwrap();
        assert!(result.starts_with(b"old\na\nb\nc\n"));
        assert_eq!(result.len(), ned_git::cli::OUTPUT_LIMIT + 10);
    }

    #[test]
    fn retention_drops_the_oldest_of_each_session() {
        let engine = engine(|_| {});
        let root = repository("ckpt-prune");
        let c = open(&engine, &root);
        let idle = || Ok(std::collections::HashSet::new());
        for n in 0..4 {
            write(&root, "a.txt", &format!("version {n}\n"));
            create(&engine, &c, "s", &format!("turn {n}"));
        }
        create(&engine, &c, "t", "other");
        // The age rule protects even checkpoints beyond the per-session count.
        let young = Retention {
            keep: 2,
            max_age: Duration::from_secs(3600),
        };
        assert_eq!(engine.rt.block_on(c.prune(young, idle)).expect("pruned"), 0);
        let keep_two = Retention {
            keep: 2,
            max_age: Duration::ZERO,
        };
        let base = c.reference("s", 1);
        engine.rt.block_on(async {
            let busy = c.repo().checkpoint_lane().await;
            let review = std::cell::Cell::new(false);
            let mut pruning = Box::pin(c.prune(keep_two, || {
                Ok(review.get().then(|| base.clone()).into_iter().collect())
            }));
            assert!(futures_util::poll!(&mut pruning).is_pending());
            review.set(true);
            drop(busy);
            assert_eq!(pruning.await.expect("pruned"), 1);
        });
        let (_, commit, expected) = engine
            .rt
            .block_on(c.snapshot_diff(&base, &[], CancelToken::detached()))
            .unwrap();
        write(&root, "new.rs", "fn main() {}\n");
        let reviewed = Capture::Reviewed {
            base: &commit,
            expected: &expected,
        };
        assert!(matches!(
            engine
                .rt
                .block_on(c.create_matching("s", None, "finish", reviewed, CancelToken::detached())),
            Err(GitError::Changed(_))
        ));
        let (query, _, tree) = engine
            .rt
            .block_on(c.snapshot_diff(&base, &[], CancelToken::detached()))
            .expect("refresh the open review");
        let diff = engine
            .rt
            .block_on(c.diff_since(&base, CancelToken::detached()))
            .unwrap();
        let path = ned_git::parse::quoted_path::RepoPath::from("new.rs");
        let shown = engine.rt.block_on(async {
            use ned_base::{BatchLimits, Merge, batch_reader};
            let (sink, mut files) = batch_reader(BatchLimits::BYTES);
            let stream = c.repo().stream(query, sink, CancelToken::detached());
            let mut shown = ned_git::parse::diff::DiffSet::default();
            while let Some(batch) = files.recv().await {
                shown.merge(batch);
            }
            stream.finished().await.unwrap();
            shown
        });
        assert!(shown.file(&path).unwrap().1.protected);
        assert!(diff.file(&path).unwrap().1.protected);
        assert!(engine.rt.block_on(c.reverse_apply_diff(&diff, &tree)).is_err());
        assert!(root.join("new.rs").exists());
        let dropped = engine.rt.block_on(c.prune(keep_two, idle)).expect("pruned");
        assert_eq!(dropped, 1);
        let left: Vec<(String, u32)> = engine
            .rt
            .block_on(c.list(None))
            .expect("listed")
            .iter()
            .map(|l| (l.at.session.to_string(), l.at.n))
            .collect();
        assert!(left.contains(&("s".to_owned(), 4)) && left.contains(&("s".to_owned(), 3)));
        assert!(left.contains(&("t".to_owned(), 1)));
        assert_eq!(left.len(), 3);
        assert_eq!(engine.rt.block_on(c.prune(keep_two, idle)).expect("pruned"), 0);
        let expire = Retention {
            keep: 0,
            max_age: Duration::ZERO,
        };
        engine.rt.block_on(c.prune(expire, idle)).expect("prune again");
        write(&root, "a.txt", "reopened\n");
        assert_eq!(create(&engine, &c, "s", "next").at.n, 5);
        assert!(
            engine
                .rt
                .block_on(c.reverse_apply(&base, &[], CancelToken::detached()))
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).expect("worktree"),
            "reopened\n"
        );
    }

    #[test]
    fn cancellation_while_queued_does_not_wait_for_the_current_checkpoint() {
        let engine = engine(|_| {});
        let root = repository("ckpt-wait");
        let c = open(&engine, &root);
        engine.rt.block_on(async {
            let _busy = c.repo().checkpoint_lane().await;
            let cancel = CancelToken::detached();
            let mut create = Box::pin(c.create("s", "queued", cancel.clone()));
            assert!(futures_util::poll!(&mut create).is_pending());
            cancel.cancel();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), create)
                    .await
                    .unwrap(),
                Err(GitError::Cancelled)
            );
        });
    }

    #[test]
    fn a_checkpoint_lock_does_not_consume_a_number() {
        let engine = engine(|_| {});
        let root = repository("ckpt-lock");
        let c = open(&engine, &root);
        let lock = root
            .join(".git")
            .join(format!("{}.lock", c.reference("s", 1).refname()));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        let result = engine
            .rt
            .block_on(c.create("s", "locked", CancelToken::detached()));
        assert!(matches!(result, Err(GitError::Failed { .. })), "{result:?}");
        assert!(lock.exists());
        assert!(engine.rt.block_on(c.list(None)).unwrap().is_empty());
    }
}
