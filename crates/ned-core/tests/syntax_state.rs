// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

mod syntax {
    use std::time::{Duration, Instant};

    use ned_base::{BufferId, LanguageId, ModeId, Pos, UnitId};
    use ned_core::buffer::{BufferKind, BufferSpec};
    use ned_core::cx::{AsyncCx, Cx};
    use ned_core::edit::commit::commit_buffer;
    use ned_core::editor::Editor;
    use ned_core::mode::activate::set_major;
    use ned_core::registry::{OwnerClass, Registrar};
    use ned_core::syntax::barrier::{self, await_fresh};
    use ned_core::syntax::decorator;
    use ned_core::syntax::languages::{self, prepare};
    use ned_core::syntax::sched;
    use ned_core::syntax::state::state;
    use ned_text::Text;
    use tokio::task::LocalSet;

    use super::common::TestCore;

    fn update<R>(core: &AsyncCx, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
        core.update(f).expect("free")
    }

    fn mode(core: &AsyncCx, name: &str) -> ModeId {
        core.read(|r| r.editor().reg.modes.id(name))
            .expect("free")
            .unwrap_or_else(|| panic!("mode {name}"))
    }

    fn buffer(core: &AsyncCx, name: &str, text: &str, mode_name: &str) -> BufferId {
        let mode = mode(core, mode_name);
        update(core, |cx| {
            let spec = BufferSpec::new(name, BufferKind::File).with_text(Text::from(text));
            let b = cx.editor().create_buffer(spec);
            set_major(cx, b, mode).expect("a major mode");
            b
        })
    }

    fn insert(core: &AsyncCx, b: BufferId, at: usize, text: &str) {
        update(core, |cx| {
            cx.edit(b).expect("editable").insert(at, text).expect("inserted");
            commit_buffer(cx, b);
        });
    }

    fn version(core: &AsyncCx, b: BufferId) -> ned_base::Version {
        core.read(|r| r.editor().buffers.get(b).map(|b| b.version()))
            .expect("free")
            .expect("the buffer")
    }

    #[test]
    fn edits_are_mapped_until_the_next_parse_lands() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let b = buffer(&t.core, "lib.rs", "fn a() {}\n", "rust");
            await_fresh(&t.core, b).await.expect("the first tree");
            insert(&t.core, b, 0, "// note\n");
            update(&t.core, |cx| ned_core::syntax::sched::sync(cx.editor(), b));
            let (fresh, pending) = t
                .core
                .read(|r| {
                    let s = state(r.editor(), b).expect("the state");
                    (s.is_fresh(version_of(r.editor(), b)), s.pending().len())
                })
                .expect("free");
            assert!(!fresh, "the tree is the old text's");
            assert_eq!(pending, 1, "one map since");
            let v = await_fresh(&t.core, b).await.expect("the second tree");
            let (fresh, pending, stats) = t
                .core
                .read(|r| {
                    let s = state(r.editor(), b).expect("the state");
                    (s.is_fresh(v), s.pending().len(), barrier::stats(r.editor()))
                })
                .expect("free");
            assert!(fresh && pending == 0, "the new tree covers the edit");
            assert_eq!(stats.calls, 2, "{stats:?}");
        });
    }

    fn version_of(ed: &ned_core::editor::Editor, b: BufferId) -> ned_base::Version {
        ed.buffers.get(b).expect("the buffer").version()
    }

    #[test]
    fn indentation_waits_for_quit_or_the_typing_deadline_and_reuses_checkpoints() {
        use std::pin::pin;
        use std::sync::Arc;
        use std::task::Poll;

        use ned_base::{CancelToken, Prio, QuitGen};
        use ned_core::syntax::state::indent_views;

        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let prefix = "int x;\n".repeat(6_000);
            let source = format!("{prefix}void f(void) {{\n    x++;\n}}\n");
            let b = buffer(&t.core, "last.c", &source, "c");
            settle(&t.core, &[b]).await;
            let blocks = |_: &Editor, _: &Text| std::iter::once(6_001..6_002).collect::<Vec<_>>();
            let budget = t.core.services().cpu.budget();
            let shared = budget.try_acquire(Prio::Background).expect("shared permit");
            let reserve = budget.try_acquire(Prio::Interactive).expect("reserve permit");

            let quit = Arc::new(QuitGen::new());
            let command = CancelToken::quit_scoped(&quit);
            let mut tab = pin!(indent_views(&t.core, b, &command, None, blocks));
            assert!(futures_util::poll!(tab.as_mut()).is_pending());
            command.detach();
            quit.bump();
            assert!(matches!(
                futures_util::poll!(tab.as_mut()),
                Poll::Ready(Err(ned_core::command::CmdError::Cancelled))
            ));

            let typed = CancelToken::detached();
            let until = t.core.services().clock.now() + barrier::MAX_WAIT;
            let mut newline = pin!(indent_views(&t.core, b, &typed, Some(until), blocks));
            assert!(futures_util::poll!(newline.as_mut()).is_pending());
            super::common::advance(&t.core, barrier::MAX_WAIT);
            assert!(matches!(
                futures_util::poll!(newline.as_mut()),
                Poll::Ready(Ok(None))
            ));
            assert!(!typed.is_cancelled());
            drop((shared, reserve));

            let views = indent_views(&t.core, b, &typed, None, blocks)
                .await
                .expect("indent");
            assert_eq!(views.expect("one function").len(), 1);
            update(&t.core, |cx| {
                let s = state(cx.editor(), b).expect("syntax");
                let syntax = s.syntax(s.synced_text());
                assert!(syntax.fontify_state(prefix.len(), 1024).is_some());
            });
            // A second step cannot start a new wait, even with warm checkpoints.
            let late = indent_views(&t.core, b, &typed, Some(until), blocks).await;
            assert!(matches!(late, Ok(None)));
        });
    }

    async fn until(core: &AsyncCx, what: &str, done: impl Fn(&Editor) -> bool) {
        let started = Instant::now();
        while !core.read(|r| done(r.editor())).expect("free") {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn tree_sexp(core: &AsyncCx, b: BufferId) -> String {
        core.read(|r| {
            state(r.editor(), b)
                .and_then(|s| s.tree())
                .map(|t| t.root().to_sexp())
        })
        .expect("free")
        .expect("a tree")
    }

    fn override_positions(core: &AsyncCx, b: BufferId) -> Vec<Pos> {
        core.read(|r| state(r.editor(), b).map(|s| s.overrides().iter().map(|(p, _)| p).collect()))
            .expect("free")
            .expect("a state")
    }

    #[test]
    fn an_edit_during_the_first_parse_is_mapped_onto_its_tree() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let rust = t
                .core
                .read(|r| languages::languages(r.editor()).by_name("rust"))
                .expect("free")
                .expect("built in");
            // Rust is ready, so the buffer's first parse starts at once.
            prepare(&t.core, rust).await.expect("Rust prepares");
            let source = "fn a() {}\n".repeat(200);
            let b = buffer(&t.core, "first.rs", &source, "rust");
            // Don't yield until the scheduler has synced the edit to the in-flight parse.
            update(&t.core, |cx| ned_core::syntax::sched::refresh(cx, b));
            insert(&t.core, b, 0, "// hello world\n");
            update(&t.core, |cx| ned_core::syntax::sched::sync(cx.editor(), b));
            let v = await_fresh(&t.core, b).await.expect("a fresh tree");
            assert_eq!(v, version(&t.core, b));
            let fresh = buffer(&t.core, "fresh.rs", &format!("// hello world\n{source}"), "rust");
            await_fresh(&t.core, fresh).await.expect("its tree");
            assert_eq!(
                tree_sexp(&t.core, b),
                tree_sexp(&t.core, fresh),
                "the tree is the text's, not the first parse's left unedited"
            );
        });
    }

    #[test]
    fn a_landing_maps_the_new_overrides_once() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let mut source = String::new();
            for i in 0..300 {
                source.push_str(&format!("fn f{i}() {{ let c = '('; let d = ')'; }}\n"));
            }
            let b = buffer(&t.core, "chars.rs", &source, "rust");
            await_fresh(&t.core, b).await.expect("the first tree");
            assert!(
                !override_positions(&t.core, b).is_empty(),
                "char literals have overrides"
            );
            // The parse includes `x`. When it lands, `y` has been synced and `zz` is still pending.
            insert(&t.core, b, 0, "x");
            update(&t.core, |cx| ned_core::syntax::sched::refresh(cx, b));
            insert(&t.core, b, 0, "y");
            update(&t.core, |cx| ned_core::syntax::sched::sync(cx.editor(), b));
            insert(&t.core, b, 0, "zz");
            until(&t.core, "the landing", |ed| {
                state(ed, b).is_some_and(|s| !s.parsing())
            })
            .await;
            update(&t.core, |cx| ned_core::syntax::sched::sync(cx.editor(), b));
            let fresh = buffer(&t.core, "fresh.rs", &format!("zzyx{source}"), "rust");
            await_fresh(&t.core, fresh).await.expect("its tree");
            assert_eq!(
                override_positions(&t.core, b),
                override_positions(&t.core, fresh),
                "the overrides sit where the text's are"
            );
        });
    }

    #[test]
    fn pair_checkpoints_follow_the_overrides_a_new_tree_brings() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            // Until the tree marks `'('` as a character, Rust's table pairs it with the trailing `)`.
            let source = format!("fn f() {{ let c = '('; }}\n{})\n", "// filler\n".repeat(2000));
            // Past the first stack checkpoint, which the first query leaves holding the paren.
            let pos = source.len() * 3 / 4;
            let pairs = |core: &AsyncCx, b: BufferId| {
                update(core, |cx| {
                    ned_core::syntax::matching::pair_candidates(cx.editor(), b, ('(', ')'), pos, 1, None)
                })
            };
            let b = buffer(&t.core, "chars.rs", &source, "rust");
            update(&t.core, |cx| ned_core::syntax::sched::refresh(cx, b));
            assert_eq!(
                pairs(&t.core, b).len(),
                1,
                "the table alone pairs the character's paren"
            );
            let kept = t
                .core
                .read(|r| {
                    let buffer = r.editor().buffers.get(b).expect("the buffer");
                    let checkpoints = buffer.ext.get::<ned_core::syntax::matching::PairCheckpoints>();
                    checkpoints.map(|c| (c.version() == Some(buffer.version()), c.len()))
                })
                .expect("free");
            assert_eq!(
                kept,
                Some((true, 2)),
                "the checkpoints are kept for the next query"
            );
            await_fresh(&t.core, b).await.expect("the tree");
            let fresh = buffer(&t.core, "fresh.rs", &source, "rust");
            await_fresh(&t.core, fresh).await.expect("its tree");
            assert_eq!(
                pairs(&t.core, b),
                pairs(&t.core, fresh),
                "the tree's overrides count"
            );
            assert!(pairs(&t.core, b).is_empty());
        });
    }

    fn define(cx: &mut Cx<'_>, unit: UnitId, name: &str, manifest: &str) -> LanguageId {
        let ed = cx.editor();
        let extras = languages::DefineExtras::default();
        let (registry, id) =
            languages::define(languages::languages(ed), name, manifest, &extras).expect("a language");
        languages::install_definition(&mut Registrar::new(ed, unit, OwnerClass::Base), registry, id);
        id
    }

    fn face_at(core: &AsyncCx, b: BufferId, at: usize) -> Option<&'static str> {
        core.read(|r| {
            decorator::highlights(r.editor(), b, at..at + 1)
                .into_iter()
                .find(|(range, _)| range.contains(&at))
                .map(|(_, face)| face)
        })
        .expect("free")
    }

    fn hold_full(cx: &mut Cx<'_>, full: bool) {
        let flags = sched::HoldFlags {
            full,
            ..sched::HoldFlags::default()
        };
        sched::hold(cx, flags);
    }

    /// Repeated idle checks give whole-file results time to land or queue under [`hold_full`].
    async fn settle(core: &AsyncCx, buffers: &[BufferId]) {
        let started = Instant::now();
        let mut idle = 0;
        while idle < 3 {
            assert!(started.elapsed() < Duration::from_secs(60), "the parses");
            update(core, |cx| buffers.iter().for_each(|&b| sched::refresh(cx, b)));
            tokio::time::sleep(Duration::from_millis(10)).await;
            idle = if core.services().cpu.is_idle() {
                idle + 1
            } else {
                0
            };
        }
    }

    async fn refresh_until(core: &AsyncCx, buffers: &[BufferId], done: impl Fn() -> bool) -> bool {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > Duration::from_secs(60) {
                return false;
            }
            update(core, |cx| buffers.iter().for_each(|&b| sched::refresh(cx, b)));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    const FENCED: &str = "```python\nx = 1\n```\n";

    /// `nosuch` and `python` must have equal length to compare faces at the same offset.
    async fn markdown_ready(core: &AsyncCx) -> Option<&'static str> {
        let warm = buffer(core, "warm.md", "# Warm\n\n```nosuch\nx = 1\n```\n", "markdown");
        await_fresh(core, warm).await.expect("Markdown's tree");
        settle(core, &[warm]).await;
        face_at(core, warm, "# Warm\n\n".len() + FENCED.find('1').expect("1"))
    }

    /// Release both results together so the second buffer waits for the first to prepare Python.
    #[test]
    fn buffers_injecting_a_language_being_prepared_are_parsed_in_it_once_it_is_ready() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let plain = markdown_ready(&t.core).await;
            update(&t.core, |cx| hold_full(cx, true));
            let md = [
                buffer(&t.core, "one.md", FENCED, "markdown"),
                buffer(&t.core, "two.md", FENCED, "markdown"),
            ];
            settle(&t.core, &md).await;
            update(&t.core, |cx| hold_full(cx, false));
            let one = FENCED.find('1').expect("1");
            let faces = || md.map(|b| face_at(&t.core, b, one));
            let parsed = refresh_until(&t.core, &md, || {
                let [first, second] = faces();
                first != plain && second == first
            })
            .await;
            assert!(parsed, "both blocks in Python's faces: {:?}", faces());
        });
    }

    #[test]
    fn changing_injectability_updates_settled_and_in_flight_hosts() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let plain = markdown_ready(&t.core).await;
            let md = buffer(&t.core, "code.md", FENCED, "markdown");
            let one = FENCED.find('1').expect("1");
            settle(&t.core, &[md]).await;
            assert_ne!(face_at(&t.core, md, one), plain);
            update(&t.core, |cx| hold_full(cx, true));
            let pending = buffer(&t.core, "pending.md", FENCED, "markdown");
            settle(&t.core, &[pending]).await;
            let unit = update(&t.core, |cx| {
                assert!(state(cx.editor(), pending).expect("host").parsing());
                let unit = cx.editor().units.open("test");
                define(
                    cx,
                    unit,
                    "python",
                    "injectable = false\n[grammar]\nname = 'python'",
                );
                hold_full(cx, false);
                unit
            });
            let hosts = [md, pending];
            settle(&t.core, &hosts).await;
            assert_eq!(hosts.map(|b| face_at(&t.core, b, one)), [plain; 2]);
            update(&t.core, |cx| ned_core::unit::rollback(cx, unit));
            settle(&t.core, &hosts).await;
            for b in hosts {
                assert_ne!(face_at(&t.core, b, one), plain);
            }
        });
    }

    #[test]
    fn a_failed_load_cannot_block_the_definition_that_replaced_it() {
        let t = TestCore::new();
        LocalSet::new().block_on(&t.rt, async {
            let unit = update(&t.core, |cx| cx.editor().units.open("test"));
            let id = update(&t.core, |cx| {
                define(cx, unit, "c", "[grammar]\nlibrary = 'missing-c-library'")
            });
            let budget = t.core.services().cpu.budget();
            let permit = budget
                .try_acquire(ned_base::Prio::Background)
                .expect("the test core's CPU permit");
            let mut old = std::pin::pin!(languages::prepare_at(&t.core, id, ned_base::Prio::Background));
            assert!(futures_util::poll!(old.as_mut()).is_pending());
            update(&t.core, |cx| define(cx, unit, "c", "[grammar]\nname = 'c'"));
            drop(permit);
            assert!(matches!(old.await, Err(ned_core::command::CmdError::Cancelled)));
            prepare(&t.core, id)
                .await
                .expect("the replacement C grammar loads");
        });
    }
}
