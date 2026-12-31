// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod menus {
    use std::sync::Arc;

    use ned_app::headless::{Harness, HarnessOpts, ext};
    use ned_core::keymap::map::{Binding, SlotKey};
    use ned_core::menu::{DEFAULT_DETAIL, MAX_DETAIL, SuffixAction, engine, history};
    use ned_core::{CmdFlags, Editor};
    use ned_git::cli::version::GitVersion;
    use ned_git_ui::menus::{ItemAction, MenuContext, MenuData, RepoConfig, generate, menu_names, read_menu};
    use rustc_hash::FxHashSet;

    fn harness() -> Harness {
        Harness::new(HarnessOpts {
            services: ext::services("git"),
            ..HarnessOpts::default()
        })
        .expect("a harness")
    }

    #[test]
    fn a_direct_push_before_the_menu_opens_follows_the_schemes_edit() {
        use ned_core::menu::edit::{self, Edit};
        use ned_core::registry::OwnerClass;
        let mut h = harness();
        let store = h.core().services().store.clone();
        history::save(&store, "git.push", Some(&[Arc::from("--no-verify")]));
        h.update(|cx| {
            let edit = Edit {
                source: Arc::from("keys/mine.lua"),
                entries: [(Arc::from("--no-verify"), None)].into(),
                ..Edit::default()
            };
            let unit = cx.editor().units.open("scheme mine");
            let menus = [(Arc::from("git.push"), edit)].into();
            edit::install_edits(cx, unit, OwnerClass::Scheme, &Default::default(), menus)
                .expect("a scheme edit");
        });
        let data = read_menu(h.core(), "git.push")
            .expect("the data")
            .expect("the push menu");
        assert!(
            data.switches.iter().all(|s| &*s.arg != "--no-verify"),
            "{:?}",
            data.switches
        );
        h.keys("M-x")
            .type_text("help.describe_command")
            .keys("RET")
            .type_text("git.push_upstream")
            .keys("RET");
        let help = h.buffer("Help");
        assert!(help.contains("git push -v --progress REMOTE"), "{help}");
        assert!(!help.contains("--no-verify"), "{help}");
        assert_eq!(
            history::saved(&store, "git.push"),
            Some(vec![Arc::from("--no-verify")]),
            "the store keeps what only the scheme hides"
        );
    }

    #[test]
    fn the_log_menu_can_toggle_the_saved_file_log_default() {
        let mut h = harness();
        let store = h.core().services().store.clone();
        let menu = ned_git_ui::log::LOG_MENU;
        let saved = vec![Arc::from("--follow"), Arc::from("--max-count=7")];
        history::save(&store, menu, Some(&saved));
        h.keys("M-x").type_text(menu).keys("RET");
        let card = h.buffer("menu");
        assert!(card.contains("--follow"), "{card}");
        let active = h.core().read(|r| engine::args(r.editor())).expect("free");
        assert_eq!(active, saved);
        h.keys("- f");
        let active = h.core().read(|r| engine::args(r.editor())).expect("free");
        assert_eq!(active, [Arc::from("--max-count=7")]);
        assert_eq!(history::saved(&store, menu), Some(saved));
    }

    #[test]
    fn a_saved_log_with_both_searches_uses_the_last_one() {
        let mut h = harness();
        h.run(
            "define",
            |core| async move { ned_git_ui::commit::ensure_menus(&core) },
        )
        .expect("the task finished")
        .expect("the log menu");
        let name = "git.log_menu";
        let args = [Arc::from("-Sone"), Arc::from("-Gtwo")];
        history::save(&h.core().services().store, name, Some(&args));
        let restored = h.update(|cx| engine::command_value(cx, name));
        assert_eq!(restored, Some(vec![Arc::from("-Gtwo")]));
    }

    fn all(h: &Harness) -> Vec<MenuData> {
        let core = h.core();
        menu_names(core)
            .expect("the menus' data")
            .iter()
            .map(|name| read_menu(core, name).expect("a menu").expect("its data"))
            .collect()
    }

    /// Exercise status on a tracking branch and a file buffer on detached HEAD without remotes.
    fn places() -> [MenuContext; 2] {
        let config = b"remote.origin.url\n../origin.git\0branch.main.remote\norigin\0\
                       branch.main.merge\nrefs/heads/main\0";
        [
            MenuContext {
                git_buffer: true,
                changes: true,
                status: true,
                git_version: Some(GitVersion::new(2, 48, 0)),
                branch: Some("main".to_owned()),
                config: RepoConfig::parse(config),
                refs: ["refs/remotes/origin/main".to_owned()].into_iter().collect(),
                ..MenuContext::default()
            },
            MenuContext::default(),
        ]
    }

    #[test]
    fn the_last_fast_forward_switch_wins_without_removing_saved_choices() {
        use ned_core::registry::{OwnerClass, Registrar};

        let mut h = harness();
        let menu = read_menu(h.core(), "git.merge").expect("menu").expect("merge");
        let store = h.core().services().store.clone();
        h.update(|cx| {
            let spec = generate(cx.editor(), &menu, &MenuContext::default()).spec;
            let unit = cx.editor().units.open("merge menu");
            let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::Base);
            engine::define_generated(&mut reg, spec).expect("menu definition");
        });
        for (previous, selected) in [("--no-ff", "--ff-only"), ("--ff-only", "--no-ff")] {
            let args = [Arc::from(previous), Arc::from(selected)];
            history::save(&store, "git.merge", Some(&args));
            h.update(|cx| {
                engine::start(cx, "git.merge").expect("open");
                assert_eq!(engine::args(cx.editor()), [Arc::from(selected)]);
                if selected != "--ff-only" {
                    engine::press(cx, "-f").expect("select fast-forward only");
                }
                for key in ["e", "n"] {
                    assert!(engine::press(cx, key).is_err(), "a fast-forward cannot stop");
                }
                engine::press(cx, "-n").expect("select no fast-forward");
                assert_eq!(engine::args(cx.editor()), [Arc::from("--no-ff")]);
                engine::press(cx, "e").expect("can edit the merge message");
            });
            assert_eq!(history::saved(&store, "git.merge"), Some(args.to_vec()));
        }
    }

    #[test]
    fn merge_and_rebase_require_the_matching_refs_and_sequence() {
        use ned_git::parse::sequencer::SequenceKind;

        let h = harness();
        let has = |name: &str, ctx: &MenuContext, key: &str| {
            let data = read_menu(h.core(), name).expect("menu").expect("its data");
            h.core()
                .read(|r| {
                    let spec = generate(r.editor(), &data, ctx).spec;
                    spec.groups
                        .iter()
                        .flat_map(|g| &g.suffixes)
                        .any(|s| &*s.key == key)
                })
                .expect("free")
        };
        let [mut ctx, detached] = places();
        assert!(!has("git.merge", &ctx, "a"));
        ctx.other_branch = true;
        assert!(has("git.merge", &ctx, "a"));
        assert!(!has("git.rebase", &detached, "t"));
        assert!(!has("git.rebase", &ctx, "p"));
        ctx.config = RepoConfig::parse(b"remote.origin.url\n../origin.git\0branch.main.pushRemote\norigin\0");
        assert!(has("git.rebase", &ctx, "p"));
        ctx.refs.clear();
        assert!(!has("git.rebase", &ctx, "p"));
        ctx.sequence = Some(SequenceKind::Merge);
        assert!(!has("git.rebase", &ctx, "i"));
        for interactive in [true, false] {
            ctx.sequence = Some(SequenceKind::Rebase { interactive });
            assert_eq!(has("git.rebase", &ctx, "e"), interactive);
        }
    }

    #[test]
    fn every_menu_builds_at_default_and_full_detail() {
        let h = harness();
        let menus = all(&h);
        assert!(menus.len() >= 17, "the git menus: {}", menus.len());
        let names: Vec<&str> = menus.iter().map(|m| &*m.name).collect();
        let validate = |data: &MenuData, ctx: &MenuContext, detail: &str| {
            let spec = h
                .core()
                .read(|r| generate(r.editor(), data, ctx).spec)
                .expect("free");
            spec.validate()
                .unwrap_or_else(|err| panic!("{} at {detail} detail in {ctx:?}: {err}", data.name));
            spec
        };
        for data in &menus {
            // A customization can show any entry, so each needs a key of its own.
            let mut raised = data.clone();
            raised.detail = MAX_DETAIL;
            let shown = |detail: &mut u8| *detail = (*detail).max(DEFAULT_DETAIL);
            raised.switches.iter_mut().for_each(|s| shown(&mut s.detail));
            raised.options.iter_mut().for_each(|o| shown(&mut o.detail));
            for group in &mut raised.groups {
                group.items.iter_mut().for_each(|i| shown(&mut i.detail));
            }
            for ctx in places() {
                let spec = validate(data, &ctx, "default");
                validate(&raised, &ctx, "full");
                for suffix in spec.groups.iter().flat_map(|g| &g.suffixes) {
                    if let SuffixAction::Menu(sub) = &suffix.action {
                        assert!(names.contains(&&**sub), "{} opens no menu {sub}", data.name);
                    }
                }
            }
        }
    }

    #[test]
    fn every_git_menu_command_and_dispatch_key_resolves() {
        let mut h = harness();
        let data = all(&h);
        assert!(data.iter().any(|m| &*m.name == "git.dispatch"), "the dispatch");
        h.core()
            .read(|r| {
                let ed = r.editor();
                for menu in &data {
                    for item in menu.groups.iter().flat_map(|g| &g.items) {
                        match &item.action {
                            ItemAction::Command(name) => {
                                assert!(ed.reg.commands.id(name).is_some(), "{}: {name}", menu.name);
                            }
                            ItemAction::Binding(key) if &*menu.name == "git.dispatch" => assert!(
                                bound(ed, key).is_some_and(|name| delivered(ed, &name)),
                                "unbound dispatch key {key}"
                            ),
                            _ => {}
                        }
                    }
                }
            })
            .expect("free");

        // Menus made with `ned.menu.define` can also open menus from the Lua data.
        h.run(
            "define",
            |core| async move { ned_git_ui::commit::ensure_menus(&core) },
        )
        .expect("ran")
        .expect("the file dispatch's menus");
        h.core()
            .read(|r| {
                let ed = r.editor();
                let defined = engine::names(ed);
                assert!(defined.iter().any(|n| &**n == "git.file_dispatch"), "{defined:?}");
                for menu in defined.iter().filter(|name| name.starts_with("git.")) {
                    let spec = engine::spec(ed, menu).expect("a defined menu");
                    for suffix in spec.groups.iter().flat_map(|g| &g.suffixes) {
                        match &suffix.action {
                            SuffixAction::Command(name) => assert!(delivered(ed, name), "{menu}: {name}"),
                            SuffixAction::Menu(sub) => assert!(
                                engine::spec(ed, sub).is_some() || data.iter().any(|m| m.name == *sub),
                                "{menu} opens no menu {sub}"
                            ),
                            SuffixAction::Call(_) => {}
                        }
                    }
                }
            })
            .expect("free");
    }

    fn bound(ed: &Editor, key: &str) -> Option<String> {
        let Ok(SlotKey::Keys(keys)) = SlotKey::parse(key) else {
            return None;
        };
        let [key] = keys.keys() else {
            return None;
        };
        let mut pending = vec![ed.reg.keymaps.id("git-page")?];
        let mut seen = FxHashSet::default();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let km = ed.reg.keymaps.get(id)?;
            match km.lookup(*key) {
                Some(Binding::Command(call)) => return Some(call.name.to_string()),
                Some(Binding::When(inner, _)) => {
                    if let Binding::Command(call) = inner.as_ref() {
                        return Some(call.name.to_string());
                    }
                }
                Some(Binding::Hide | Binding::Undefined) => return None,
                Some(Binding::Prefix(_)) | None => {}
            }
            pending.extend(km.parents.iter().rev());
        }
        None
    }

    /// Whether command `name` is a real command, not the catalogue's placeholder.
    fn delivered(ed: &Editor, name: &str) -> bool {
        let commands = &ed.reg.commands;
        commands
            .id(name)
            .and_then(|id| commands.get(id))
            .is_some_and(|def| !def.flags.contains(CmdFlags::PLACEHOLDER))
    }
}
