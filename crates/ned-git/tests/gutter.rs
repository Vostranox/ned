// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod support;

mod gutter {
    use std::path::Path;
    use std::time::Duration;

    use ned_base::CancelToken;
    use ned_git::blobs::BlobCache;
    use ned_git::eol::{Clean, EolRule, LineEnds, Route};
    use ned_git::gutter::{self, Base};
    use ned_git::ops::ApplyTarget;
    use ned_git::parse::quoted_path::RepoPath;
    use ned_git::{ApplyArgs, GitError, RepoHandle, WriteOp};
    use ned_platform::test_tools::{GitHook, git_wrapper};
    use ned_text::{Text, TextMeta};
    use tokio_util::bytes::Bytes;

    use crate::support::{
        CHANGED, Engine, Scratch, aged, base_env, engine, engine_with_env, git_command, git_ok, scratch,
        wait_until,
    };

    fn repository(name: &str) -> Scratch {
        let root = scratch(name).subdir("repo");
        std::fs::create_dir_all(&root).expect("the repository");
        git_ok(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), numbered(1..10)).expect("a file");
        std::fs::write(root.join("b.txt"), "b\n").expect("a file");
        std::fs::create_dir_all(root.join("src")).expect("a directory");
        std::fs::write(root.join("src/lib.rs"), "fn f() {}\n").expect("a file");
        std::fs::create_dir_all(root.join("dir with space")).expect("a directory");
        std::fs::write(root.join("dir with space/f g.txt"), "spaced\n").expect("a file");
        git_ok(&root, &["add", "-A"]);
        git_ok(&root, &["commit", "-q", "-m", "Initial"]);
        root
    }

    /// Git for Windows runs filters in its own `sh`, so use the tool's full path.
    fn filter(command: &str) -> String {
        let (tool, args) = command.split_once(' ').unwrap_or((command, ""));
        let program = ned_platform::test_tools::posix_tool(tool);
        let program = ned_platform::path::shown(Path::new(&program)).into_owned();
        format!(
            "{} {args}",
            ned_platform::env::shell::ShellKind::Posix.quote(&program)
        )
        .trim_end()
        .to_owned()
    }

    fn numbered(lines: std::ops::Range<u32>) -> String {
        lines.map(|n| format!("{n}\n")).collect()
    }

    fn open(engine: &Engine, root: &Path) -> RepoHandle {
        engine
            .rt
            .block_on(engine.service.open(root))
            .expect("the repository opens")
    }

    fn get(engine: &Engine, cache: &BlobCache, rev: &str, path: &str) -> Option<Bytes> {
        engine
            .rt
            .block_on(cache.get(rev, Path::new(path), CancelToken::detached()))
            .expect("the blob is read")
    }

    #[test]
    fn a_cached_blob_reader_leaves_a_linked_checkout_movable_and_removable() {
        let root = repository("gutter-linked-move");
        git_ok(&root, &["worktree", "add", "-qb", "topic", "../linked"]);
        let linked = root.with_file_name("linked");
        let original = std::fs::read(linked.join("b.txt")).expect("checked out file");
        let clock = std::sync::Arc::new(ned_base::ManualClock::new());
        let engine = crate::support::engine_with_clock(base_env(), clock, |_| {});
        let repo = open(&engine, &linked);
        let registration = repo.paths().git_dir.clone();
        let cache = BlobCache::new(repo);
        let bytes = get(&engine, &cache, "HEAD", "b.txt").expect("the tracked blob");
        assert_eq!(bytes.as_ref(), original.as_slice());
        assert!(cache.is_running());
        git_ok(&root, &["worktree", "move", "../linked", "../moved"]);
        assert!(cache.is_running());
        let moved = root.with_file_name("moved");
        assert_eq!(std::fs::read(moved.join("b.txt")).expect("moved file"), original);
        git_ok(&root, &["worktree", "remove", "../moved"]);
        assert!(cache.is_running());
        assert!(!registration.try_exists().expect("check the registration"));
        let list = git_ok(&root, &["worktree", "list", "--porcelain"]);
        assert_eq!(
            list.lines().filter(|line| line.starts_with("worktree ")).count(),
            1
        );
    }

    #[test]
    fn a_background_read_git_is_stuck_on_does_not_hold_up_one_someone_waits_for() {
        use ned_platform::test_tools::{GitHook, git_wrapper};

        let root = repository("gutter-stuck-reader");
        let script = root.join(".git/hold-cat-file");
        let hold = r#"case " $* " in
  *" cat-file "*) if mkdir "$0.first" 2>/dev/null; then touch "$0.held"; while test -f "$0.hold"; do sleep .05; done; fi ;;
esac"#;
        let program = git_wrapper(&script, GitHook::Before(hold));
        std::fs::write(script.with_extension("hold"), "").expect("hold the first cat-file");
        let engine = engine(|config| {
            config.git = program;
            config.read_silence = Duration::from_secs(1);
        });
        let background = BlobCache::new(open(&engine, &root));
        let user = background.interactive();
        let stuck = {
            let background = background.clone();
            engine.rt.spawn(async move {
                background
                    .get("HEAD", Path::new("a.txt"), CancelToken::detached())
                    .await
            })
        };
        assert!(wait_until(Duration::from_secs(10), || script
            .with_extension("held")
            .exists()));
        let read = engine
            .rt
            .block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    user.get("HEAD", Path::new("b.txt"), CancelToken::detached()),
                )
                .await
            })
            .expect("not held up by the stuck read")
            .expect("the read");
        assert_eq!(read.as_deref(), Some(&b"b\n"[..]));
        let failed = engine
            .rt
            .block_on(stuck)
            .expect("joined")
            .expect_err("the stuck read stops");
        assert!(failed.to_string().contains("without output"), "{failed}");
        std::fs::remove_file(script.with_extension("hold")).expect("release");
    }

    #[test]
    fn a_stored_lfs_pointer_is_never_a_worktree_base() {
        let engine = engine(|_| {});
        let root = repository("gutter-lfs");
        let pointer = b"version https://git-lfs.github.com/spec/v1\n\
            oid sha256:b1c3e68a1372e4822234698bae3276be9137939a0285c0f9aafdea9ea6ede9bb\nsize 28\n";
        std::fs::write(root.join("data.csv"), pointer).unwrap();
        git_ok(&root, &["add", "data.csv"]);
        git_ok(&root, &["commit", "-qm", "LFS pointer"]);
        let cache = BlobCache::new(open(&engine, &root));
        let oid = git_ok(&root, &["rev-parse", ":data.csv"]);
        let stored = engine
            .rt
            .block_on(cache.stored(oid.trim(), CancelToken::detached()))
            .unwrap();
        assert_eq!(stored.as_deref(), Some(pointer.as_slice()));
        for rev in ["HEAD", ":"] {
            let result = engine
                .rt
                .block_on(cache.get(rev, Path::new("data.csv"), CancelToken::detached()));
            assert!(result.unwrap_err().to_string().contains("LFS base unavailable"));
        }
    }

    #[test]
    fn bases_skip_lfs_downloads_and_reject_filter_expansion() {
        let engine = engine(|_| {});
        engine.trust_repositories();
        let root = repository("gutter-limits");
        std::fs::write(root.join(".gitattributes"), "a.txt filter=lfs\n").unwrap();
        let read = || {
            let cache = BlobCache::new(open(&engine, &root));
            engine
                .rt
                .block_on(cache.get("HEAD", Path::new("a.txt"), CancelToken::detached()))
        };
        git_ok(
            &root,
            &[
                "config",
                "filter.lfs.smudge",
                "printf '%s' \"$GIT_LFS_SKIP_SMUDGE\"",
            ],
        );
        assert_eq!(read().unwrap().unwrap().as_ref(), b"1");
        git_ok(&root, &["config", "filter.lfs.smudge", "printf '%033554433d' 1"]);
        assert!(read().is_err(), "a partial base cannot be compared");
    }

    #[test]
    fn filters_that_change_the_length_keep_the_answers_apart() {
        let engine = engine(|_| {});
        engine.trust_repositories();
        let root = repository("gutter-lengths");
        git_ok(&root, &["config", "filter.cut.smudge", &filter("head -c 3")]);
        git_ok(&root, &["config", "filter.cut.clean", &filter("cat")]);
        git_ok(&root, &["config", "filter.upper.smudge", &filter("tr a-z A-Z")]);
        git_ok(&root, &["config", "filter.upper.clean", &filter("cat")]);
        let attributes = "*.crlf text eol=crlf\n*.id ident\n*.cut filter=cut\n*.low filter=upper\n";
        std::fs::write(root.join(".gitattributes"), attributes).expect("attributes");
        std::fs::write(root.join("x.crlf"), "one\r\ntwo\r\n").expect("a file");
        std::fs::write(root.join("x.id"), "$Id$\n").expect("a file");
        std::fs::write(root.join("x.cut"), "long contents\n").expect("a file");
        std::fs::write(root.join("x.low"), "quiet\n").expect("a file");
        git_ok(&root, &["add", "-A"]);
        git_ok(&root, &["commit", "-q", "-m", "Filters"]);
        let id = git_ok(&root, &["rev-parse", "HEAD:x.id"]).trim().to_owned();
        let cache = BlobCache::new(open(&engine, &root));
        // A wrong length would give another request this one's bytes.
        let names = ["x.crlf", "x.id", "x.cut", "x.low", "a.txt", "b.txt"];
        let reads = names.map(|name| cache.get("HEAD", Path::new(name), CancelToken::detached()));
        let read = engine.rt.block_on(futures_util::future::join_all(reads));
        let read: Vec<Option<Bytes>> = read.into_iter().map(|r| r.expect("read")).collect();
        let expected = [
            "one\r\ntwo\r\n".to_owned(),
            format!("$Id: {id} $\n"),
            "lon".to_owned(),
            "QUIET\n".to_owned(),
            numbered(1..10),
            "b\n".to_owned(),
        ];
        for ((name, got), want) in names.iter().zip(&read).zip(&expected) {
            assert_eq!(got.as_deref(), Some(want.as_bytes()), "{name}");
        }
        assert_eq!(cache.processes_started(), 1);
    }

    #[test]
    fn cancelling_a_blob_read_ends_its_external_filter() {
        let engine = engine(|_| {});
        engine.trust_repositories();
        let root = repository("gutter-cancel-filter");
        std::fs::write(root.join(".gitattributes"), "a.txt filter=slow\n").unwrap();
        git_ok(&root, &["config", "filter.slow.smudge", &filter("sleep 60")]);
        let cache = BlobCache::new(open(&engine, &root));
        let cancel = CancelToken::detached();
        let read_cancel = cancel.clone();
        let read = engine
            .rt
            .spawn(async move { cache.get("HEAD", Path::new("a.txt"), read_cancel).await });
        let filtering = || {
            engine
                .jobs
                .list()
                .iter()
                .any(|job| job.label.contains("cat-file --filters"))
        };
        assert!(
            wait_until(Duration::from_secs(10), filtering),
            "filter job started"
        );
        cancel.cancel();
        assert!(
            wait_until(Duration::from_secs(5), || read.is_finished() && !filtering()),
            "filter job stopped"
        );
        assert!(engine.rt.block_on(read).unwrap().is_err());
    }

    #[test]
    fn a_partial_clone_fetches_the_blob_a_visit_asks_for() {
        let engine = engine(|_| {});
        let origin = repository("gutter-partial");
        std::fs::write(origin.join("b.txt"), "newer\n").expect("a file");
        git_ok(&origin, &["commit", "-qam", "Newer"]);
        git_ok(&origin, &["config", "uploadpack.allowFilter", "true"]);
        git_ok(&origin, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        let old = git_ok(&origin, &["rev-parse", "HEAD~1:b.txt"]);
        let clone = scratch("gutter-partial-clone").subdir("repo");
        let shown = ned_platform::path::shown(&origin).into_owned();
        let url = format!("file://{}{shown}", if shown.starts_with('/') { "" } else { "/" });
        let clone_arg = clone.to_string_lossy();
        git_ok(&origin, &["clone", "-q", "--filter=blob:none", &url, &clone_arg]);

        let cache = BlobCache::new(open(&engine, &clone)).interactive();
        let oid = std::sync::Arc::from(old.trim());
        let cancel = CancelToken::detached;
        let stored = engine.rt.block_on(cache.stored(&oid, cancel()));
        assert_eq!(stored, Ok(None), "the clone lacks the old blob");
        let fetched = engine.rt.block_on(cache.fetch(&oid, cancel()));
        assert_eq!(fetched, Ok(Some(Bytes::from_static(b"b\n"))));
    }

    fn cat_file_jobs(engine: &Engine) -> usize {
        engine
            .jobs
            .list()
            .iter()
            .filter(|job| job.label.contains("cat-file"))
            .count()
    }

    #[test]
    fn the_process_ends_with_the_last_clone() {
        let engine = engine(|_| {});
        let root = repository("gutter-end");
        let cache = BlobCache::new(open(&engine, &root));
        let clone = cache.clone();
        get(&engine, &cache, "HEAD", "a.txt");
        drop(cache);
        assert_eq!(cat_file_jobs(&engine), 1, "a clone keeps it");
        drop(clone);
        assert!(
            wait_until(Duration::from_secs(5), || cat_file_jobs(&engine) == 0),
            "cat-file ended"
        );
    }

    #[test]
    fn stopping_a_silent_batch_releases_all_visits_and_the_next_read_restarts_git() {
        use ned_platform::test_tools::{GitHook, git_wrapper};
        let bin = scratch("batch-stall");
        let block = r#"case " $* " in
  *" cat-file --batch "*) while test -f .git/hold; do sleep 0.05; done ;;
esac"#;
        let engine = engine(|cfg| cfg.git = git_wrapper(&bin.join("git-batch"), GitHook::Before(block)));
        let root = repository("gutter-stall");
        std::fs::write(root.join(".git/hold"), "").unwrap();
        let repo = open(&engine, &root);
        let cache = BlobCache::shared(&repo);
        let tasks = ["a.txt", "b.txt"].map(|file| {
            let id = git_ok(&root, &["rev-parse", &format!("HEAD:{file}")]);
            let blobs = cache.clone();
            engine
                .rt
                .spawn(async move { blobs.stored(id.trim(), CancelToken::detached()).await })
        });
        assert!(wait_until(Duration::from_secs(10), || cache.objects_asked() == 2
            && !repo.internal_jobs().is_empty()));
        let job = repo
            .internal_jobs()
            .into_iter()
            .find(|j| j.name.contains("cat-file"))
            .unwrap();
        assert!(
            job.activity.borrow().job.is_some(),
            "a running read can be stopped"
        );
        job.stop.cancel();
        for task in tasks {
            assert_eq!(engine.rt.block_on(task).unwrap(), Err(GitError::Cancelled));
        }
        std::fs::remove_file(root.join(".git/hold")).unwrap();
        assert_eq!(
            get(&engine, &cache, "HEAD", "b.txt").as_deref(),
            Some(&b"b\n"[..])
        );
        assert_eq!(cache.processes_started(), 2);
    }

    fn two_hunks(engine: &Engine, root: &Path) -> (BlobCache, Text) {
        let cache = BlobCache::new(open(engine, root));
        let now = Text::from("1\nTWO\n3\n4\n5\n6\n7\nEIGHT\n9\n");
        (cache, now)
    }

    #[test]
    fn one_hunk_is_staged_against_the_index() {
        let engine = engine(|_| {});
        let root = repository("gutter-stage");
        let (cache, now) = two_hunks(&engine, &root);
        let index = get(&engine, &cache, ":", "a.txt").expect("in the index");
        let hunks = gutter::diff(&index, &now);
        assert_eq!(hunks.len(), 2);
        let patch = gutter::hunk_patch("a.txt", &index, &now, &hunks[1], false);
        let repo = open(&engine, &root);
        let op = WriteOp::apply(patch, ApplyArgs::stage()).expect("a patch");
        engine.rt.block_on(repo.write(op)).expect("staged");
        assert_eq!(
            git_ok(&root, &["diff", "--cached", "-U0", "--no-prefix"])
                .lines()
                .filter(|l| l.starts_with(['+', '-']) && !l.starts_with("+++") && !l.starts_with("---"))
                .collect::<Vec<_>>(),
            ["-8", "+EIGHT"]
        );
        let index = get(&engine, &cache, ":", "a.txt").expect("in the index");
        assert_eq!(gutter::diff(&index, &now).len(), 1);
    }

    #[test]
    fn one_hunk_is_reverted_in_the_worktree() {
        let engine = engine(|_| {});
        let root = repository("gutter-revert");
        let (cache, now) = two_hunks(&engine, &root);
        std::fs::write(root.join("a.txt"), now.rope().to_string()).expect("the buffer saved");
        let index = get(&engine, &cache, ":", "a.txt").expect("in the index");
        let hunks = gutter::diff(&index, &now);
        let patch = gutter::hunk_patch("a.txt", &index, &now, &hunks[0], true);
        let args = ApplyArgs {
            target: ApplyTarget::Worktree,
            ..ApplyArgs::stage()
        };
        let repo = open(&engine, &root);
        let op = WriteOp::apply(patch, args).expect("a patch");
        engine.rt.block_on(repo.write(op)).expect("reverted");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).expect("the file"),
            "1\n2\n3\n4\n5\n6\n7\nEIGHT\n9\n"
        );
    }

    fn rule(engine: &Engine, cache: &BlobCache, path: &str) -> EolRule {
        let (path, cancel) = (Path::new(path), CancelToken::detached());
        engine.rt.block_on(async {
            let rule = cache.ask_rule(path).expect("in the worktree").read(&cancel).await;
            let index_has_crlf = cache
                .index_has_crlf(path, cancel)
                .await
                .expect("the index is read");
            EolRule {
                index_has_crlf,
                ..rule.expect("the rule is read")
            }
        })
    }

    fn stored(engine: &Engine, cache: &BlobCache, rev: &str, path: &str) -> Option<Bytes> {
        let read = cache.stored_blob(rev, Path::new(path), CancelToken::detached());
        engine
            .rt
            .block_on(read)
            .expect("the blob is read")
            .map(|blob| blob.data)
    }

    fn store(root: &Path, path: &str, contents: &[u8]) {
        std::fs::write(root.join("stored"), contents).expect("a file");
        let oid = git_ok(root, &["hash-object", "-w", "--no-filters", "stored"]);
        let info = format!("100644,{},{path}", oid.trim());
        git_ok(root, &["update-index", "--add", "--cacheinfo", &info]);
        std::fs::remove_file(root.join("stored")).expect("removed");
    }

    fn hunks_of_git(root: &Path) -> std::collections::HashMap<String, Vec<[std::ops::Range<u32>; 2]>> {
        let out = git_command(root)
            .args(["diff", "-U0", "--text", "--no-ext-diff", "--no-color", "HEAD"])
            .output()
            .expect("git runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let lines = |range: &str| {
            let (start, count) = range[1..].split_once(',').unwrap_or((&range[1..], "1"));
            let (start, count): (u32, u32) =
                (start.parse().expect("a line"), count.parse().expect("a count"));
            // An empty range names the line before it.
            let first = if count == 0 { start } else { start - 1 };
            first..first + count
        };
        let mut found = std::collections::HashMap::<String, Vec<_>>::new();
        let mut file = String::new();
        for line in String::from_utf8_lossy(&out.stdout).split('\n') {
            if let Some(path) = line.strip_prefix("+++ b/") {
                file = path.to_owned();
            } else if let Some(ranges) = line.strip_prefix("@@ ") {
                let mut ranges = ranges.split(' ');
                let (old, new) = (
                    ranges.next().expect("the old lines"),
                    ranges.next().expect("the new lines"),
                );
                found
                    .entry(file.clone())
                    .or_default()
                    .push([lines(old), lines(new)]);
            }
        }
        found
    }

    #[test]
    fn a_buffer_differs_from_head_where_git_diff_says_so() {
        const ATTRIBUTES: [&str; 17] = [
            "",
            "text",
            "-text",
            "binary",
            "text=auto",
            "text=input",
            "text=true",
            "text=true -crlf",
            "text -crlf",
            "crlf",
            "-crlf",
            "crlf=input",
            "-crlf eol=crlf",
            "eol=lf",
            "eol=crlf",
            "text=auto eol=lf",
            "text=auto eol=crlf",
        ];
        const SETTINGS: [&[(&str, &str)]; 5] = [
            &[],
            &[("core.autocrlf", "false"), ("core.eol", "crlf")],
            &[("core.autocrlf", "true")],
            &[("core.autocrlf", "input")],
            &[("core.autocrlf", "2")],
        ];
        let numbered =
            |ending: &str| -> Vec<String> { (1..=12).map(|n| format!("line {n}{ending}")).collect() };
        let mut contents: Vec<(&str, String, String)> = Vec::new();
        for (blob, stored) in [("lf", numbered("\n")), ("crlf", numbered("\r\n"))] {
            for ending in ["\n", "\r\n"] {
                let edited = |line: usize, with: &str| {
                    let mut lines = numbered(ending);
                    lines[2] = format!("edited{ending}");
                    lines[line] = with.to_owned();
                    lines.concat()
                };
                let plain = format!("line 10{ending}");
                let mut last = edited(9, &plain);
                last.push('\u{1a}');
                // 128 printable characters for each control character are the limit for text.
                let limit = |more: usize| edited(9, &format!("{}\u{1}{ending}", "a".repeat(more)));
                let near = 128 - "line 1line 2editedline 4line 5line 6line 7line 8line 9line 11line 12".len();
                for now in [
                    edited(9, &plain),
                    edited(9, "a\rb\r\n"),
                    edited(9, "a\r\r\n"),
                    edited(9, "a\0b\r\n"),
                    edited(9, "mixed\r\n"),
                    edited(9, "mixed\n"),
                    edited(9, &format!("a\u{1b}[0m\t{ending}")),
                    last,
                    limit(near),
                    limit(near - 1),
                ] {
                    contents.push((blob, stored.concat(), now));
                }
            }
        }
        // A lone CR in the blob keeps `text=auto` from seeing its CRLFs.
        let with_cr = numbered("\r\n").concat().replace("line 5", "li\rne 5");
        contents.push((
            "crlf and a cr",
            with_cr.clone(),
            with_cr.replace("line 7", "seven"),
        ));
        contents.push(("cr", "a\rb\nc\n".into(), "a\rb\r\nC\r\n".into()));
        contents.push(("cr", "a\rb\nc\n".into(), "ab\r\nc\r\n".into()));

        let root = scratch("gutter-line-ends");
        git_ok(&root, &["init", "-q", "-b", "main"]);
        let mut attributes = String::new();
        let mut files = Vec::new();
        for (a, attribute) in ATTRIBUTES.iter().enumerate() {
            attributes.push_str(&format!("/a{a}-* {attribute}\n"));
            for (c, (_, stored, now)) in contents.iter().enumerate() {
                let path = format!("a{a}-{c}.txt");
                std::fs::write(root.join(&path), stored).expect("a file");
                files.push((path, *attribute, c, now));
            }
        }
        // Commit before adding attributes so blobs keep the original bytes.
        git_ok(&root, &["add", "."]);
        git_ok(&root, &["commit", "-q", "-m", "Files"]);
        std::fs::write(root.join(".gitattributes"), attributes).expect("the attributes");
        for (path, _, _, now) in &files {
            std::fs::write(root.join(path), now).expect("a file");
            // A different mtime forces Git to compare contents.
            aged(&root.join(path), CHANGED);
        }
        for settings in SETTINGS {
            let engine = engine(|_| {});
            for (key, value) in settings {
                git_ok(&root, &["config", key, value]);
            }
            let cache = BlobCache::new(open(&engine, &root));
            let theirs = hunks_of_git(&root);
            let eol = git_ok(&root, &["ls-files", "--eol"]);
            let of_git = |path: &str| {
                let line = eol
                    .lines()
                    .find(|l| l.ends_with(&format!("\t{path}")))
                    .expect("listed");
                let attr = line.split_once("attr/").expect("its attributes").1;
                attr.split_once('\t').expect("the path").0.trim().to_owned()
            };
            for (path, attribute, c, now) in &files {
                let rule = rule(&engine, &cache, path);
                let what = format!("{attribute:?} under {settings:?}, {} {now:?}", contents[*c].0);
                if settings.is_empty() && *c == 0 {
                    let expected = match of_git(path).as_str() {
                        "" | "-text" => LineEnds::Never,
                        "text=auto" | "text=auto eol=lf" | "text=auto eol=crlf" => LineEnds::Auto,
                        "text" | "text eol=lf" | "text eol=crlf" => LineEnds::Always,
                        other => panic!("{other}"),
                    };
                    assert_eq!(rule.line_ends, expected, "{what}");
                }
                assert_eq!(rule.route, Route::Stored);
                let now = Text::from(now.as_str());
                let clean = Clean::of(&rule, &now, &TextMeta::default());
                let base = Base::new(stored(&engine, &cache, "HEAD", path).expect("at HEAD"));
                let ours: Vec<_> = base
                    .diff_as(&now, clean)
                    .into_iter()
                    .map(|h| [h.base_lines, h.lines])
                    .collect();
                assert_eq!(
                    &ours,
                    theirs.get(path).unwrap_or(&Vec::new()),
                    "{what}: {rule:?} {clean:?}"
                );
            }
            for (key, _) in settings {
                git_ok(&root, &["config", "--unset", key]);
            }
        }
    }

    fn system_env(root: &Path) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        let global = root.join(".git/global-config");
        std::fs::write(&global, "").expect("a configuration");
        base_env()
            .into_iter()
            .filter(|(name, _)| name != "GIT_CONFIG_NOSYSTEM" && name != "GIT_CONFIG_GLOBAL")
            .chain([("GIT_CONFIG_GLOBAL".into(), global.into_os_string())])
            .collect()
    }

    /// Git for Windows sets `core.autocrlf` in the system configuration.
    #[test]
    fn rules_read_the_system_config() {
        let root = repository("gutter-system-config");
        let system = root.join(".git/system-config");
        std::fs::write(&system, "[core]\n\tautocrlf = true\n").expect("a configuration");
        let mut env = system_env(&root);
        env.push(("GIT_CONFIG_SYSTEM".into(), system.into_os_string()));
        let engine = engine_with_env(env, |_| {});
        let cache = BlobCache::new(open(&engine, &root));
        assert_eq!(rule(&engine, &cache, "a.txt").line_ends, LineEnds::Auto);
    }

    #[test]
    fn a_conflicted_file_s_own_side_tells_whether_the_index_has_crlfs() {
        let engine = engine(|_| {});
        let root = repository("gutter-conflict-crlf");
        let cache = BlobCache::new(open(&engine, &root));
        let has = |path: &str| {
            let read = cache.index_has_crlf(Path::new(path), CancelToken::detached());
            engine.rt.block_on(read).expect("the index is read")
        };
        assert!(!has("a.txt"));
        assert!(!has("missing"));
        store(&root, "a.txt", b"1\r\n2\r\n");
        assert!(has("a.txt"));
        store(&root, "a.txt", b"1\r\n2\r3\r\n");
        assert!(!has("a.txt"), "a lone CR: git takes it for binary");
        let oid = |contents: &str| {
            std::fs::write(root.join("side"), contents).expect("a file");
            git_ok(&root, &["hash-object", "-w", "--no-filters", "side"])
                .trim()
                .to_owned()
        };
        let (ours, theirs) = (oid("ours\r\n"), oid("theirs\n"));
        let info = format!(
            "0 {} 0\ta.txt\n100644 {ours} 2\ta.txt\n100644 {theirs} 3\ta.txt\n",
            "0".repeat(40)
        );
        let mut update = git_command(&root)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("git runs");
        std::io::Write::write_all(&mut update.stdin.take().expect("piped"), info.as_bytes())
            .expect("written");
        assert!(update.wait().expect("ends").success());
        assert!(has("a.txt"), "ours, stage 2");
    }

    #[test]
    fn a_write_runs_only_while_the_index_holds_its_entry() {
        let engine = engine(|_| {});
        let root = repository("gutter-entry");
        let repo = open(&engine, &root);
        let cache = BlobCache::new(repo.clone());
        let path = Path::new("a.txt");
        let entry = |rev: &str| {
            let read = cache.entry(rev, path, CancelToken::detached());
            engine.rt.block_on(read).expect("read").expect("an entry")
        };
        let write = |oid: &str, expected| {
            let op = WriteOp::replacing_entry(&RepoPath::from("a.txt"), expected, Some(oid));
            engine.rt.block_on(repo.write(op))
        };
        let (first, other) = (
            entry(":"),
            git_ok(&root, &["rev-parse", "HEAD:b.txt"]).trim().to_owned(),
        );
        write(&other, first.clone()).expect("the entry is the expected one");
        assert_eq!(&*entry(":").oid, other);
        let refused = write(&first.oid, first.clone()).expect_err("the entry changed");
        assert_eq!(refused, GitError::IndexMoved);
        assert_eq!(&*entry(":").oid, other, "nothing was written");
        // A mode change invalidates the expected entry even when the blob ID still matches.
        let current = entry(":");
        git_ok(&root, &["update-index", "--chmod=+x", "a.txt"]);
        assert_eq!(write(&first.oid, current), Err(GitError::IndexMoved));
        git_ok(&root, &["update-index", "--force-remove", "a.txt"]);
        assert_eq!(write(&other, first), Err(GitError::IndexMoved));
    }

    #[test]
    fn an_index_replaced_with_the_same_timestamp_has_new_entries() {
        let engine = engine(|_| {});
        let root = repository("gutter-index-time");
        let cache = BlobCache::new(open(&engine, &root));
        let index = root.join(".git/index");
        let read = || {
            aged(&index, CHANGED);
            let entry = cache.entry(":", Path::new("a.txt"), CancelToken::detached());
            engine.rt.block_on(entry).expect("read").expect("an entry")
        };

        let first = read();
        let other = git_ok(&root, &["rev-parse", "HEAD:b.txt"]).trim().to_owned();
        assert_ne!(&*first.oid, other);
        let info = format!("100644,{other},a.txt");
        git_ok(&root, &["update-index", "--cacheinfo", &info]);
        assert_eq!(&*read().oid, other);
    }

    /// Git rechecks the entry under the index lock after ned's check.
    #[test]
    fn a_write_does_not_replace_an_entry_written_after_its_check() {
        let root = repository("gutter-entry-race");
        let hook = r#"case " $* " in
    *" apply "*) if test -f .git/race; then mv .git/race .git/raced; sh .git/raced; fi ;;
esac"#;
        let program = git_wrapper(&root.join("../race-git"), GitHook::Before(hook));
        let engine = engine(|config| config.git = program);
        let repo = open(&engine, &root);
        let cache = BlobCache::new(repo.clone());
        // Git for Windows rejects double quotes even in an index-only name.
        let odd = if ned_platform::RUNNING_ON_WINDOWS {
            "d/caf\u{e9} [q].txt"
        } else {
            "d/caf\u{e9} \"q\".txt"
        };
        let first = git_ok(&root, &["rev-parse", "HEAD:a.txt"]).trim().to_owned();
        let other = git_ok(&root, &["rev-parse", "HEAD:b.txt"]).trim().to_owned();
        let third = git_ok(&root, &["rev-parse", "HEAD:src/lib.rs"]).trim().to_owned();
        for name in ["a.txt", odd] {
            let info = |mode: &str, oid: &str| format!("{mode},{oid},{name}");
            let entry = || {
                let read = cache.entry(":", Path::new(name), CancelToken::detached());
                let entry = engine.rt.block_on(read).expect("read");
                entry.map(|e| (e.oid.to_string(), e.mode))
            };
            let race = |mode: &str, oid: &str| {
                let script = format!("git update-index --cacheinfo '{}'\n", info(mode, oid));
                std::fs::write(root.join(".git/race"), script).expect("the other program");
            };
            let write = |to: Option<&str>| {
                let read = cache.entry(":", Path::new(name), CancelToken::detached());
                let from = engine.rt.block_on(read).expect("read").expect("an entry");
                let op = WriteOp::replacing_entry(&RepoPath::from(name), from, to);
                let result = engine.rt.block_on(repo.write(op)).map(drop);
                assert!(!root.join(".git/race").exists(), "the other program ran");
                result
            };
            git_ok(
                &root,
                &["update-index", "--add", "--cacheinfo", &info("100644", &first)],
            );
            for to in [Some(&*third), None] {
                race("100644", &other);
                assert_eq!(write(to), Err(GitError::IndexMoved), "{name}");
                assert_eq!(entry(), Some((other.clone(), 0o100_644)), "{name}");
                git_ok(&root, &["update-index", "--cacheinfo", &info("100644", &first)]);
            }
            // Preserve a concurrent mode change.
            race("100755", &first);
            assert_eq!(write(Some(&third)), Ok(()), "{name}");
            assert_eq!(entry(), Some((third.clone(), 0o100_755)), "{name}");
            assert_eq!(write(None), Ok(()), "{name}");
            assert_eq!(entry(), None, "{name}");
        }
    }
}
