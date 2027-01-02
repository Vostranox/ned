// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Duration;

use ned_api::server::{self, ServerOptions, Status};
use ned_app::headless::{Harness, HarnessOpts, ext, lua};
use ned_core::menu::spec::{MAX_DETAIL, MenuOption, SuffixAction};

use super::*;

// These menus only dispatch. Use entry ids because a binding can resolve to another command.
#[rustfmt::skip]
const EMPTY: &[(&str, &str)] = &[
    ("git.branch_configure", "branch.description branch.merge branch.rebase branch.pushRemote pull.rebase \
        remote.pushDefault update_default_branch branch.autoSetupMerge \
        branch.autoSetupRebase"),
    ("git.compare", "compare_dwim compare_stage resolve_mergetool mergetool compare_unstaged \
        compare_staged compare_worktree compare_commit compare_range compare_stash"),
    ("git.dispatch", "cherry_pick branch bisect commit clone diff diff_change compare_at_point compare \
        fetch pull help.describe_mode section_info ignore init status_jump status_dwim \
        display_buffer log log_change merge remote submodule subtree push run_git_here \
        rebase tag notes revert am patch reset show_refs cherries stash worktree run apply \
        apply_3way reverse discard stage stage_intent_to_add unstage stage_all \
        stage_all_untracked unstage_all refresh_current_buffer quit_buffer \
        toggle_section_at_point visit_thing_at_point all_bindings"),
    ("git.file_dispatch", "file_stage file_unstage file_untrack file_rename file_delete file_checkout \
        file_restore diff diff_buffer_file log_menu log_buffer_file log_trace log_merged \
        blame_menu blame_toggle blame_removal blame_reverse blame.line_toggle blame_quit \
        blob_previous blob_next find_file blob_visit_file status display_repository_buffer \
        commit edit_line_commit"),
    ("dir.git", "dir.git_next_action dir.git_create_repo"),
    ("git.gitignore", "gitignore_topdir gitignore_subdir gitignore_gitdir gitignore_global skip_worktree \
        no_skip_worktree assume_unchanged no_assume_unchanged"),
    ("git.patch", "patch_create am patch_apply patch_save request_pull"),
    ("git.remote_configure", "remote.url remote.fetch remote.pushurl remote.push remote.tagOpt \
        remote.followRemoteHEAD"),
    ("git.reset", "branch_reset file_checkout reset_mixed reset_soft reset_hard reset_keep reset_index \
        reset_worktree"),
    ("git.run", "run_git run_git_here run_shell shell.async_here run_gitk run_gitk_all \
        run_gitk_branches run_git_gui mergetool"),
    ("git.status_jump", "jump_to_stashes jump_to_tracked jump_to_untracked jump_to_ignored jump_to_unstaged \
        jump_to_staged jump_to_unpulled_from_upstream jump_to_unpulled_from_pushremote \
        jump_to_unpushed_to_upstream jump_to_unpushed_to_pushremote \
        jump_to_assume_unchanged jump_to_skip_worktree jump_to_section"),
    ("git.subtree", "subtree_import subtree_export"),
];

fn sample(o: &MenuOption) -> Vec<Arc<str>> {
    let value = match &*o.arg {
        "--depth=" => "3",
        "--branch=" => "main",
        "--origin=" => "example",
        "--prefix=" => "folder",
        "--ref=" => "n",
        "--exec=" => "true",
        "--format=" => "%s",
        "--sort=" => "refname",
        "--mainline=" | "-p" => "1",
        "--date=" => "2020-01-01T12:00:00Z",
        "--since=" => "2000-01-01",
        "--until=" => "2090-01-01",
        "--jobs=" | "--graph-lane-limit=" => "2",
        "-L" => "1,1:a.txt",
        "--max-count=" => "17",
        "--unified=" => "5",
        "--reuse-message=" | "--reedit-message=" | "--contains=" => "HEAD",
        // Bare merge filters expand to HEAD. Exercise the explicit operands independently.
        "--no-merged=" | "--merged=" => "main",
        "--term-old=" => "old",
        "--term-new=" => "new",
        "-w" => "72",
        "--" => "a.txt",
        _ => o.choices.first().map_or("test", |v| &**v),
    };
    o.arguments(&[value])
}

// Keep each control's spelling and kind. Keys and descriptions play no part in this test.
fn controls(script: &mut String, spec: &MenuSpec) {
    let name = spec.name.strip_prefix("git.").unwrap();
    write!(script, "controls[{name:?}] = [=[switches={{").unwrap();
    for s in &spec.switches {
        write!(script, "{{{:?},{:?},'Switch'}},", s.key, s.arg).unwrap();
    }
    script.push_str("},options={");
    for o in &spec.options {
        write!(script, "{{{:?},", o.key).unwrap();
        if o.kind == OptionKind::Switches {
            write!(script, "'Option',id={:?},switches={{", o.id).unwrap();
            for choice in &o.choices {
                write!(script, "{choice:?},").unwrap();
            }
            script.push('}');
        } else {
            write!(
                script,
                "{:?},'Option',attached={},files={}",
                o.arg,
                o.kind == OptionKind::Attached,
                o.kind == OptionKind::Files
            )
            .unwrap();
        }
        script.push_str("},");
    }
    script.push_str("},]=]\n");
}

fn cases(spec: &MenuSpec, action: &str, script: &mut String) {
    let rule = row(&spec.name, action).unwrap_or_else(|| panic!("undeclared {} {action}", spec.name));
    let menu = spec.name.strip_prefix("git.").unwrap();
    let name = action.strip_prefix("git.").unwrap_or(action);
    let mut groups: Vec<Vec<Arc<str>>> = Vec::new();
    let mut unrelated = Vec::new();
    let mut local = Vec::new();
    let mut hidden = spec.clone();
    hidden.detail = 0;
    let switches = spec.switches.iter().map(|s| vec![s.arg.clone()]);
    for mut words in switches.chain(spec.options.iter().map(sample)) {
        let id = control(spec, &words[0], None).unwrap();
        let label = format!("{} {action} {id}", spec.name);
        if id == "--graph-lane-limit=" && usage(rule, id) == Some(Git) {
            words.push(Arc::from("--graph"));
        }
        let mut selected = words.clone();
        select(&hidden, action, &mut selected).unwrap();
        assert!(selected.is_empty(), "hidden {label}");
        selected.clone_from(&words);
        let result = select(spec, action, &mut selected);
        match usage(rule, id).unwrap_or_else(|| panic!("undeclared {label}")) {
            Refuse => {
                let error = result.unwrap_err().to_string();
                let flag = if id.starts_with('-') { id } else { &words[0] };
                assert!(error.contains(flag.trim_end_matches('=')), "{label}: {error}");
                writeln!(
                    script,
                    "refusals[#refusals+1] = {{{menu:?},{name:?},{:?},{error:?}}}",
                    words.iter().map(AsRef::as_ref).collect::<Vec<&str>>().join(" ")
                )
                .unwrap();
            }
            Unrelated(reason) => {
                result.unwrap();
                assert!(!reason.is_empty() && selected.is_empty(), "{label}");
                unrelated.extend(words);
            }
            View => {
                result.unwrap();
                assert!(selected.is_empty(), "{label}");
                unrelated.extend(words);
            }
            Editor => {
                result.unwrap();
                assert_eq!(selected, words, "{label}");
                local.extend(words);
            }
            Git => {
                result.unwrap();
                assert_eq!(selected, words, "{label}");
                // Exercise the actual action once per compatible set, including all option values.
                for group in &mut groups {
                    let n = group.len();
                    group.append(&mut words);
                    if check_combination(&spec.name, group).is_ok() {
                        break;
                    }
                    words = group.split_off(n);
                }
                if !words.is_empty() {
                    groups.push(words);
                }
            }
        }
    }
    let join = |args: &[Arc<str>]| args.iter().map(AsRef::as_ref).collect::<Vec<&str>>().join(" ");
    let unrelated = join(&unrelated);
    if groups.is_empty() && check_combination(&spec.name, &local).is_err() {
        for flag in local {
            writeln!(
                script,
                "no_git[#no_git+1] = {{{menu:?},{name:?},{flag:?},{unrelated:?}}}"
            )
            .unwrap();
        }
        return;
    }
    let local = join(&local);
    if groups.is_empty() && !(local.is_empty() && unrelated.is_empty()) {
        writeln!(
            script,
            "no_git[#no_git+1] = {{{menu:?},{name:?},{local:?},{unrelated:?}}}"
        )
        .unwrap();
    }
    for group in groups {
        let flags = join(&group);
        writeln!(
            script,
            "cases[#cases+1] = {{{menu:?},{name:?},{flags:?},{local:?},{unrelated:?}}}"
        )
        .unwrap();
    }
}

fn git_harness() -> Harness {
    Harness::new(HarnessOpts {
        services: ext::for_scenario("git", "-- ext: proc").unwrap(),
        ..HarnessOpts::default()
    })
    .unwrap()
}

#[test]
fn replay_rejects_saved_merge_strategies_that_cannot_apply_a_commit() {
    use ned_core::menu::{engine, history};

    let mut harness = git_harness();
    for (menu, action) in [
        ("git.rebase", "git.rebase_branch"),
        ("git.cherry_pick", "git.cherry_apply"),
        ("git.revert", "git.revert_and_commit"),
        ("git.merge", "git.merge_plain"),
    ] {
        let data = crate::menus::read_menu(harness.core(), menu).unwrap().unwrap();
        harness.update(|cx| {
            let mut spec = crate::menus::generate(cx.editor(), &data, &Default::default()).spec;
            spec.detail = MAX_DETAIL;
            let strategy = spec.options.iter().find(|o| &*o.arg == "--strategy=").unwrap();
            for value in ["ours", "octopus"] {
                let merge = menu == "git.merge";
                assert_eq!(strategy.choices.iter().any(|s| &**s == value), merge, "{menu}");
                let saved = strategy.arguments(&[value]);
                history::save(&cx.services().store, menu, Some(&saved));
                let mut args = engine::command_value_of(cx, &spec);
                assert_eq!(args, saved);
                let result = select(&spec, action, &mut args);
                assert_eq!(result.is_ok(), merge, "{menu} {value}: {result:?}");
            }
        });
    }
    let preference = [Arc::from("--strategy-option=ours")];
    check_combination("git.rebase", &preference).unwrap();
}

#[test]
fn saved_arguments_before_opening_menus_and_across_command_steps() {
    use ned_core::menu::{engine, history};

    // Reading the templates first would also install the Blame definition.
    let harness = git_harness();
    let core = harness.core();
    for (menu, words) in [
        ("git.blame_menu", "--first-parent --obsolete"),
        ("git.log_refresh", "--grep=helper --obsolete"),
        ("git.push", "--dry-run"),
        ("git.clone", "--no-local --shared"),
        ("git.merge", "--ff-only --no-ff"),
        ("git.rebase", "--autostash --keep-empty"),
        ("git.show_refs", "--no-merged"),
        ("git.tag", "--annotate"),
    ] {
        assert!(
            core.read(|r| engine::spec(r.editor(), menu).is_none()).unwrap(),
            "{menu}"
        );
        let args: Vec<Arc<str>> = words.split_whitespace().map(Arc::from).collect();
        history::save(&core.services().store, menu, Some(&args));
        if menu == "git.clone" {
            history::remember(&core.services().store, menu, &args);
        }
    }
    let script = concat!(include_str!("driver.lua"), "\n", include_str!("launch.lua"));
    lua::run_on(harness, "saved Git arguments", script, Default::default()).unwrap();
}

#[test]
fn every_git_menu_action_accounts_for_every_argument() {
    let mut harness = git_harness();
    // Editing templates contain both sides of every repository condition, including hidden actions.
    let templates = harness
        .run("git menu arguments", |core| async move {
            ned_core::menu::edit::templates(&core, None)
        })
        .unwrap()
        .unwrap();
    // Saving a value at high detail does not authorize it at the default detail.
    let mut rebase = (*templates["git.rebase"]).clone();
    let saved = ["--autostash", "--exec=echo hidden"].map(Arc::<str>::from);
    let mut selected = saved.to_vec();
    rebase.detail = ned_core::menu::DEFAULT_DETAIL;
    select(&rebase, "git.rebase_branch", &mut selected).unwrap();
    assert_eq!(selected, &saved[..1]);
    rebase.detail = MAX_DETAIL;
    selected = saved.to_vec();
    select(&rebase, "git.rebase_branch", &mut selected).unwrap();
    assert_eq!(selected, saved);

    let stash = &templates["git.stash_push"];
    let paths = ["--keep-index", "--", "--no-keep-index"].map(Arc::<str>::from);
    let mut selected = paths.to_vec();
    select(stash, "git.stash_push", &mut selected).unwrap();
    assert_eq!(selected, paths);

    let mut script = String::from("local controls, cases, refusals, no_git = {}, {}, {}, {}\n");
    let mut seen = BTreeSet::new();
    for (name, spec) in &templates {
        if !crate::menus::is_git_menu(name) {
            continue;
        }
        let suffixes = spec.groups.iter().flat_map(|group| &group.suffixes);
        if let Some((_, ids)) = EMPTY.iter().find(|(menu, _)| *menu == &**name) {
            assert!(spec.switches.is_empty() && spec.options.is_empty(), "{name}");
            let entries: BTreeSet<_> = suffixes
                .map(|s| s.id.strip_prefix("git.").unwrap_or(&s.id))
                .collect();
            assert_eq!(entries, ids.split_whitespace().collect(), "{name}");
            continue;
        }
        controls(&mut script, spec);
        let mut full = (**spec).clone();
        full.detail = MAX_DETAIL;
        for item in suffixes {
            let action = match &item.action {
                SuffixAction::Command(command) => command,
                SuffixAction::Menu(submenu) => {
                    assert!(matches!(
                        (&**name, &**submenu),
                        ("git.am", "git.patch_apply")
                            | ("git.log_menu", "git.shortlog")
                            | ("git.stash", "git.stash_push")
                    ));
                    continue;
                }
                SuffixAction::Call(_) => panic!("{name} {} has no argument policy", item.id),
            };
            if seen.insert((&**name, &**action)) {
                cases(&full, action, &mut script);
            }
        }
    }
    for &(name, controls, rows) in MENUS {
        let key = format!("git.{name}");
        let spec = &templates[&*key];
        let args = spec
            .switches
            .iter()
            .map(|s| &*s.arg)
            .chain(spec.options.iter().map(|o| {
                if o.kind == OptionKind::Switches {
                    &*o.id
                } else {
                    &*o.arg
                }
            }));
        assert_eq!(
            args.collect::<BTreeSet<_>>(),
            controls.split_whitespace().collect(),
            "{name}"
        );
        for &(commands, _, exceptions) in rows {
            for &(names, _) in exceptions {
                for id in names.split_whitespace() {
                    assert!(contains(controls, id), "{name} {commands} {id}");
                }
            }
        }
    }
    script.push_str(include_str!("driver.lua"));
    script.push_str(include_str!("record.lua"));

    // Reword needs an edit endpoint before it will run. The recorder stops Git before it opens an editor.
    harness.fixture().write("cli", "#!/bin/sh\nexit 76\n").unwrap();
    let options = ServerOptions {
        cli: Some(harness.fixture().path("cli")),
        export: false,
        ..ServerOptions::from_dirs(harness.isolation().dirs())
    };
    let api = harness.update(|cx| server::start(cx, options)).unwrap();
    harness
        .wait_for(|_| api.status() != Status::Starting, Duration::from_secs(20))
        .unwrap();
    assert_eq!(api.status(), Status::Listening);
    assert!(api.endpoint().unwrap().edit.is_some());
    let result = lua::run_on(harness, "git menu arguments", &script, Default::default());
    api.stop();
    result.unwrap();
}
