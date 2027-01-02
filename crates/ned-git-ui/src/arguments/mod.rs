// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The argument contract of each Git menu. Names are commands, never keys.
//! List the controls once per menu, then the exceptions to each action's rule.
//! Unlisted controls and commands fail closed, including commands added by edits.

use std::rc::Rc;
use std::sync::Arc;

use ned_core::menu::engine::{OpenMenu, top_for_help};
use ned_core::menu::spec::{MenuSpec, OptionKind, split_files};
use ned_core::{CmdError, CmdResult, Editor as NedEditor};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    Git,
    /// Consumed by ned, e.g. to select paths or draw a stat.
    Editor,
    /// Acts on the current view. Leave the edited query for the next read.
    View,
    Unrelated(&'static str),
    Refuse,
}

use Use::{Editor, Git, Refuse, Unrelated, View};

const CONFIG: Use = Unrelated("Configuration changes no command arguments");
const RESUME: Use = Unrelated("The operation has already started");
const MESSAGE: Use = Unrelated("There is no message editor");
const NO_COMMIT: Use = Unrelated("Only the changes are applied, without making a commit");
const MODULE_METHOD: Use = Unrelated("Only submodule update chooses how to check out a commit");
const FILE_LOG: Use = Unrelated("Follow applies only to the history of a single file");

type Names = &'static str;
type Row = (Names, Use, &'static [(Names, Use)]);
type Menu = (Names, Names, &'static [Row]);

const DIFF: &str = "--ignore-space-change --ignore-all-space --function-context -M -C --find-copies-harder --stat \
                    --ignore-submodules= --unified= --diff-algorithm= --";
const LOG: &str = "--simplify-by-decoration --follow --reverse --graph --decorate --first-parent \
                   --no-merges --merges --regexp-ignore-case --invert-grep --sparse --dense \
                   --ancestry-path --full-history --simplify-merges --max-count= --author= \
                   --since= --until= --grep= -G -S -L --graph-lane-limit= --no-color --patch --stat order --";
const STAT: &[(Names, Use)] = &[("--stat", Editor)];

// Argument names are exact, including '='. A cycling option of switches uses its id.
#[rustfmt::skip]
const MENUS: &[Menu] = &[
    ("am", "--3way --reject --scissors --keep --keep-non-patch --committer-date-is-author-date \
            --ignore-date --signoff -p --gpg-sign=", &[
        ("am_apply_maildir am_apply_patches", Git, &[]),
        ("am_continue am_skip am_abort", RESUME, &[]),
    ]),
    ("bisect", "--no-checkout --first-parent --term-old= --term-new=", &[
        ("bisect_start bisect_run", Git, &[]),
        ("bisect_good bisect_bad bisect_mark bisect_skip bisect_reset", RESUME, &[]),
    ]),
    ("blame_menu", "-w --root --first-parent -M -C", &[
        ("blame_toggle blame_removal blame_reverse blame.line_toggle blame.copy_hash", Git, &[]),
        ("blame_quit", View, &[]),
    ]),
    ("branch", "--merge --recurse-submodules --space", &[
        // Delete switches only for the current branch, spin-out only with local edits.
        ("checkout branch_checkout branch_and_checkout branch_orphan checkout_remote_ref \
          branch_spinoff branch_spinout branch_delete", Git,
            &[("--space", Unrelated("Only a new worktree can open in a space"))]),
        ("branch_create", Unrelated("No checkout or new worktree"), &[("--recurse-submodules", Git)]),
        ("worktree_checkout worktree_branch", Unrelated("Leaves the current checkout alone"), &[("--space", Editor)]),
        ("branch_rename branch_reset branch_shelve branch_unshelve \
          update_default_branch", Unrelated("Acts on branch refs, not a checkout request"), &[]),
        ("branch_configure menu_variable", CONFIG, &[]),
    ]),
    ("cherry_pick", "--ff -x --edit --signoff --mainline= --strategy= --gpg-sign=", &[
        ("cherry_copy cherry_harvest cherry_donate cherry_spinout cherry_spinoff", Git, &[]),
        ("cherry_apply", Git, &[("--ff -x --edit --signoff --gpg-sign=", NO_COMMIT)]),
        ("merge_squash", Git, &[("--ff -x --edit --signoff --gpg-sign=", NO_COMMIT), ("--mainline=", Refuse)]),
        ("sequencer_continue sequencer_skip sequencer_abort", RESUME, &[]),
    ]),
    ("clone", "--single-branch --no-tags --recurse-submodules --no-local --shared --no-hardlinks \
               --origin= --branch= --depth= --filter= --separate-git-dir= --template=", &[
        ("clone_regular clone_shallow clone_sparse", Git, &[]),
        ("clone_shallow_since clone_shallow_exclude", Git, &[("--depth=", Refuse)]),
        ("clone_bare clone_mirror", Git, &[("--recurse-submodules", Refuse)]),
    ]),
    ("commit", "--all --allow-empty --verbose --no-verify --reset-author --signoff --author= --date= \
                --gpg-sign= --reuse-message= --reedit-message=", &[
        ("commit_create commit_amend commit_alter commit_augment commit_fixup commit_squash \
          commit_instant_fixup commit_instant_squash", Git, &[]),
        ("commit_extend", Git, &[
            ("--reuse-message= --reedit-message=", Unrelated("Extend keeps HEAD's message"))]),
        ("commit_reword", Git, &[("--all", Refuse),
            ("--reuse-message= --reedit-message=", Unrelated("Reword edits HEAD's own message and keeps its author"))]),
        ("commit_revise", Git, &[("--all", Unrelated("Revising only the message implies --only"))]),
        ("commit_autofixup", Refuse, &[("--verbose", MESSAGE)]),
        ("commit_absorb_modules", Git, &[
            ("--all --reset-author --reuse-message= --reedit-message=", Refuse)]),
    ]),
    ("commit_absorb_menu", "--force -v", &[("commit_absorb", Git, &[])]),
    ("commit_autofixup_menu", "-vv --context= --strict=", &[("commit_autofixup", Git, &[])]),
    ("diff", DIFF, &[
        ("diff_paths", Git, &[("--stat", Editor), ("--", Refuse)]),
        ("diff_dwim diff_range diff_unstaged diff_staged diff_worktree diff_worktree_revision diff_buffer_file \
          show_commit stash_show", Git, STAT),
    ]),
    ("diff_refresh", DIFF, &[
        ("diff_refresh_buffer diff_set_defaults diff_save_defaults diff_toggle_file_filter \
          diff_switch_range_type diff_flip_revs diff_toggle_refine_hunk diff_toggle_fontify_hunk \
          toggle_buffer_lock", Git, STAT),
    ]),
    ("fetch", "--prune --tags --unshallow --force --verbose --jobs=", &[
        ("fetch_push_remote fetch_upstream fetch_elsewhere fetch_all fetch_branch fetch_refspec fetch_modules", Git, &[]),
        ("branch_configure", CONFIG, &[]),
    ]),
    ("log_menu", LOG, &[
        ("log_current log_other log_related log_branches log_all_branches log_all log_matching_branches \
          log_matching_tags log_merged", Git, &[("--decorate --stat", Editor), ("--follow", FILE_LOG)]),
        ("reflog_current reflog_head reflog_other", Git, &[("--follow", FILE_LOG),
            ("--graph --decorate --no-color --graph-lane-limit= --patch --stat -L --reverse --simplify-by-decoration --first-parent order --sparse --dense \
              --ancestry-path --full-history --simplify-merges", Refuse)]),
        ("shortlog_since shortlog_range", Git, &[("--follow", FILE_LOG),
            ("-L --patch --stat --no-color --graph-lane-limit=", Refuse),
            ("--graph --decorate", Unrelated("Shortlog groups commits instead of drawing individual rows"))]),
    ]),
    ("log_refresh", LOG, &[
        ("log_refresh_buffer log_set_defaults log_save_defaults margin_toggle margin_cycle_style \
          margin_toggle_details margin_toggle_shortstat toggle_buffer_lock", Git, &[("--decorate --stat", Editor)]),
    ]),
    ("merge", "--ff-only --no-ff -Xignore-space-change -Xignore-all-space --signoff --strategy= \
               --strategy-option= -Xdiff-algorithm= --gpg-sign=", &[
        ("merge_plain merge_absorb merge_dissolve", Git, &[]),
        ("merge_editmsg merge_nocommit", Git, &[("--ff-only", Refuse)]),
        ("merge_squash", Git, &[("--no-ff", NO_COMMIT), ("--signoff --gpg-sign=", NO_COMMIT)]),
        ("merge_preview", Unrelated("Shows the incoming diff without attempting a merge"), &[]),
        ("merge_abort commit_create", RESUME, &[]),
    ]),
    ("mergetool", "--tool=", &[("mergetool", Git, &[]), ("menu_variable", CONFIG, &[])]),
    ("notes", "--dry-run --ref= --strategy=", &[
        ("notes_edit notes_remove", Git, &[("--strategy=", Unrelated("Only notes merge combines notes"))]),
        ("notes_merge", Git, &[]),
        ("notes_prune", Git, &[("--strategy=", Unrelated("Only notes merge combines notes"))]),
        ("notes_merge_commit notes_merge_abort", RESUME, &[]),
        ("menu_variable", CONFIG, &[]),
    ]),
    ("patch_apply", "--index --cached --3way", &[("patch_apply", Git, &[])]),
    ("patch_create", "--rfc --cover-letter --ignore-space-change --ignore-all-space --in-reply-to= \
                      --thread= --from= --to= --cc= --base= --reroll-count= --interdiff= --range-diff= \
                      --subject-prefix= --cover-from-description= --notes= --output-directory= --unified= \
                      --find-renames= --find-copies= --diff-algorithm= --", &[("patch_create", Git, &[])]),
    ("pull", "--ff-only --autostash --force --rebase=", &[
        ("pull_push_remote pull_upstream pull_elsewhere", Git, &[]),
        ("pull_into_upstream", Refuse, &[("--ff-only", Unrelated("The fetch already requires a fast-forward")),
            ("--autostash", Unrelated("A background fetch never touches the worktree"))]),
        ("branch_configure menu_variable", CONFIG, &[]),
    ]),
    ("push", "--force-with-lease --force --atomic --no-verify --dry-run --set-upstream --tags \
              --follow-tags --push-option=", &[
        ("push_push_remote push_upstream push_elsewhere push_other push_refspecs push_matching \
          push_tag push_tags push_notes", Git, &[]),
        ("branch_configure", CONFIG, &[]),
    ]),
    ("rebase", "--keep-empty --update-refs --force-rebase --committer-date-is-author-date --ignore-date \
                --autosquash --autostash --interactive --no-verify --signoff --rebase-merges= --strategy= \
                --strategy-option= -Xdiff-algorithm= --exec= --gpg-sign=", &[
        ("rebase_onto_pushremote rebase_onto_upstream rebase_branch rebase_interactive rebase_subset", Git, &[]),
        // These always run with -i. The switch chooses whether to review the prepared plan.
        ("rebase_autosquash rebase_edit_commit rebase_reword_commit rebase_remove_commit edit_line_commit",
            Git, &[("--interactive", Editor)]),
        ("reshelve_since", Refuse, &[("--gpg-sign=", Git),
            ("--autostash", Unrelated("Date changes require a clean worktree and do not run rebase"))]),
        ("rebase_continue rebase_skip rebase_edit rebase_abort", RESUME, &[]),
    ]),
    ("remote", "--fetch", &[
        ("remote_add", Git, &[]),
        ("remote_rename remote_remove remote_configure remote_prune remote_prune_refspecs \
          remote_unshallow update_default_branch menu_variable", Unrelated("Fetch after add concerns new remotes only"), &[]),
    ]),
    ("revert", "--edit --no-edit --signoff --mainline= --strategy= --gpg-sign=", &[
        ("revert_and_commit", Git, &[]),
        ("revert_no_commit", Git, &[("--edit --no-edit --signoff --gpg-sign=", NO_COMMIT)]),
        ("sequencer_continue sequencer_skip sequencer_abort", RESUME, &[]),
    ]),
    ("shortlog", "--numbered --summary --email --group= --format= -w", &[("shortlog_since shortlog_range", Git, &[])]),
    ("show_refs", "--merged --no-merged --contains= --merged= --no-merged= --sort=", &[
        ("show_refs_head show_refs_current show_refs_other refs_commit_count", Git, &[]),
    ]),
    ("sparse_checkout", "--sparse-index", &[
        ("sparse_checkout_enable sparse_checkout_set sparse_checkout_add", Git, &[]),
        ("sparse_checkout_disable sparse_checkout_reapply", Unrelated("Index type is chosen at initialization"), &[]),
    ]),
    ("stash", "--include-untracked --all", &[
        ("stash_both stash_worktree stash_keep_index snapshot_both snapshot_worktree wip_commit", Editor, &[]),
        ("stash_index snapshot_index", Unrelated("Untracked files are outside the index"), &[]),
        ("stash_apply stash_pop stash_drop stash_list stash_show stash_branch stash_branch_here stash_format_patch",
            Unrelated("Uses existing stashes without collecting files"), &[]),
    ]),
    ("stash_push", "--include-untracked --all --keep-index --no-keep-index --", &[("stash_push", Git, &[])]),
    ("submodule", "--force --recursive --no-fetch --remote --all update-method", &[
        ("submodule_populate submodule_update", Git, &[("--all", Editor)]),
        ("submodule_update_all", Git, &[("--all", Unrelated("Update all always visits every module"))]),
        ("submodule_add", MODULE_METHOD, &[("--force", Git), ("--recursive --all --no-fetch", Refuse)]),
        ("submodule_register", MODULE_METHOD, &[("--all", Editor), ("--recursive --force", Refuse)]),
        ("submodule_synchronize", MODULE_METHOD, &[("--all", Editor), ("--recursive", Git), ("--force", Refuse)]),
        ("submodule_unpopulate submodule_remove", MODULE_METHOD, &[("--all", Editor), ("--force", Git), ("--recursive", Refuse)]),
        ("submodule_foreach", Unrelated("Foreach runs a command without updating the checkout"),
            &[("--recursive", Git), ("--all", Unrelated("Foreach always visits all populated modules"))]),
        ("submodule_list", Unrelated("Lists modules without changing checkouts"), &[("--recursive", Refuse)]),
        ("fetch_modules", MODULE_METHOD, &[("--force", Git), ("--no-fetch", Refuse),
            ("--all --recursive", Unrelated("Fetch modules already recurses into all populated modules"))]),
    ]),
    ("subtree_export", "--ignore-joins --rejoin --prefix= --annotate= --branch= --onto=", &[
        ("subtree_push subtree_split", Git, &[]),
    ]),
    ("subtree_import", "--squash --prefix= --message=", &[("subtree_add subtree_add_commit subtree_merge subtree_pull", Git, &[])]),
    ("tag", "--force --edit --annotate --sign --local-user=", &[
        ("tag_create tag_release", Git, &[]),
        ("tag_delete tag_prune", Unrelated("Tag creation options do not affect deletion"), &[]),
    ]),
    ("worktree", "--space --no-cone", &[
        ("worktree_checkout worktree_branch worktree_status", Editor,
            &[("--no-cone", Unrelated("Cone mode applies only to sparse worktrees"))]),
        ("worktree_add_sparse", Git, &[("--space", Editor)]),
        ("worktree_list worktree_lock worktree_unlock worktree_repair worktree_prune worktree_move worktree_delete",
            Unrelated("Neither creates nor visits a worktree"), &[]),
    ]),
];

fn contains(names: &str, name: &str) -> bool {
    names.split_ascii_whitespace().any(|n| n == name)
}

fn row(menu: &str, command: &str) -> Option<(&'static str, &'static Row)> {
    let menu = menu.strip_prefix("git.")?;
    let command = command
        .strip_prefix("git.")
        .or_else(|| command.starts_with("blame.").then_some(command))?;
    let (_, controls, rows) = MENUS.iter().find(|(name, ..)| *name == menu)?;
    let row = rows.iter().find(|(actions, ..)| contains(actions, command))?;
    Some((controls, row))
}

pub(crate) fn declared(menu: &str, command: &str) -> bool {
    row(menu, command).is_some()
}

/// File offers no rebase controls. Keep the shortcut usable with unrelated edits
/// without picking up saved Rebase options such as a shell command.
pub(crate) fn shortcut_args(menu: &str, command: &str) -> Option<Vec<String>> {
    match (menu, command) {
        (crate::commit::FILE_MENU, "git.edit_line_commit") => Some(vec!["--autostash".to_owned()]),
        _ => None,
    }
}

fn usage((controls, row): (&str, &Row), id: &str) -> Option<Use> {
    let (_, default, exceptions) = row;
    contains(controls, id).then(|| {
        exceptions
            .iter()
            .find(|(names, _)| contains(names, id))
            .map_or(*default, |(_, usage)| *usage)
    })
}

/// Options that cycle complete switches have a single id, e.g. "order".
fn control<'a>(spec: &'a MenuSpec, word: &str, open: Option<&OpenMenu>) -> Option<&'a str> {
    // A populated control stays on the card at lower detail. A direct command has no card.
    let (detail, active) = open.map_or((spec.detail, &[][..]), |m| (m.detail, m.args.as_slice()));
    if let Some(s) = spec.switches.iter().find(|s| *s.arg == *word) {
        return s.visible(detail, active).then_some(&s.arg);
    }
    let option = spec
        .options
        .iter()
        .find(|o| o.gives(word) || (o.kind == OptionKind::Files && word == "--"))?;
    let id = if option.kind == OptionKind::Switches {
        &option.id
    } else {
        &option.arg
    };
    option.visible(detail, active).then_some(id)
}

/// Do not quote user values (in particular a shell command) in a one-line error.
fn refused(command: &str, arg: &str) -> CmdError {
    let action = command.strip_prefix("git.").unwrap_or(command).replace('_', " ");
    CmdError::user(format!("{action} takes no {}", arg.trim_end_matches('=')))
}

/// Only share switches that still apply. A plain patch has no headers or commit to sign.
pub(crate) fn init_submenu(parent: Option<&OpenMenu>, child: &mut Rc<MenuSpec>) {
    let Some(parent) = parent else { return };
    let shared: &[&str] = match (&*parent.spec.name, &*child.name) {
        ("git.stash", "git.stash_push") => &["--include-untracked", "--all"],
        ("git.am", "git.patch_apply") => &["--3way", "--reject"],
        _ => return,
    };
    let switches = parent
        .spec
        .switches
        .iter()
        .filter(|s| s.visible(parent.detail, &parent.args) && shared.contains(&s.arg.as_ref()));
    // With no inclusion request, Push keeps its own saved switches.
    if &*parent.spec.name == "git.stash" && !switches.clone().any(|s| s.is_on(&parent.args)) {
        return;
    }
    // Mail accepts both switches. Plain apply cannot combine Reject with the mail default.
    let reject = switches
        .clone()
        .any(|s| &*s.arg == "--reject" && s.is_on(&parent.args));
    let child = Rc::make_mut(child);
    for switch in switches {
        let on = switch.is_on(&parent.args);
        if &*switch.arg == "--reject" && on {
            child.subject = Some(Arc::clone(&switch.arg));
            child.inherited.push(Arc::clone(&switch.arg));
        } else if child.switches.iter().any(|s| s.arg == switch.arg) {
            let implicit_merge = reject && &*switch.arg == "--3way" && parent.is_implicit(&switch.arg);
            child.init.push((Arc::clone(&switch.arg), on && !implicit_merge));
        }
    }
}

/// The same check serves menu dispatch, previews and saved values used by direct commands.
pub(crate) fn for_editor(
    ed: &NedEditor,
    spec: &MenuSpec,
    command: &str,
    args: &mut Vec<Arc<str>>,
) -> Result<bool, CmdError> {
    let open = top_for_help(ed).filter(|m| std::ptr::eq(&*m.spec, spec));
    select_for(spec, command, args, row(&spec.name, command), open)?;
    if &*spec.name == crate::repository::shortlog::MENU
        && ned_core::menu::top(ed).is_some_and(|top| top.spec.name == spec.name)
        && let Some(parent) = ned_core::menu::engine::parent(ed)
        && &*parent.spec.name == crate::log::LOG_MENU
    {
        let mut filters = parent.args.clone();
        select_for(
            &parent.spec,
            command,
            &mut filters,
            row(&parent.spec.name, command),
            Some(parent),
        )?;
        // Shortlog reports cover the whole range unless the user chose a limit.
        if parent.is_implicit(crate::log::DEFAULT_COUNT)
            && let Some(i) = split_files(&filters)
                .0
                .iter()
                .position(|a| &**a == crate::log::DEFAULT_COUNT)
        {
            filters.remove(i);
        }
        args.extend(filters);
    }
    if &*spec.name == "git.patch_apply" && command == "git.patch_apply" {
        args.extend_from_slice(&spec.inherited);
    }
    if &*spec.name == "git.am"
        && matches!(command, "git.am_apply_maildir" | "git.am_apply_patches")
        && spec
            .switches
            .iter()
            .any(|s| &*s.arg == "--3way" && MenuSpec::shows(s.detail, spec.detail) && !s.is_on(args))
    {
        args.push(Arc::from("--no-3way"));
    }
    if &*spec.name == crate::log::LOG_REFRESH_MENU
        && !args.is_empty()
        && crate::log::focused_spec(ed).is_some_and(|log| log.reflog)
    {
        // Refreshing a reflog has the same restrictions as the initial query.
        let rule = row(crate::log::LOG_MENU, "git.reflog_head");
        select_for(spec, command, args, rule, open)?;
    }
    Ok(matches!(row(&spec.name, command), Some((_, (_, View, _)))))
}

#[cfg(test)]
pub(crate) fn select(spec: &MenuSpec, command: &str, args: &mut Vec<Arc<str>>) -> CmdResult {
    select_for(spec, command, args, row(&spec.name, command), None)
}

/// Files are one option. A filename that looks like a switch must stay literal.
fn select_for(
    spec: &MenuSpec,
    command: &str,
    args: &mut Vec<Arc<str>>,
    rule: Option<(&str, &Row)>,
    open: Option<&OpenMenu>,
) -> CmdResult {
    if args.is_empty() || !crate::menus::is_git_menu(&spec.name) {
        return Ok(());
    }
    let mut selected = Vec::with_capacity(args.len());
    let (flags, files) = split_files(args);
    for word in args.iter().take(flags.len() + 1) {
        let Some(id) = control(spec, word, open) else {
            continue;
        };
        match rule.and_then(|r| usage(r, id)) {
            Some(Git | Editor) => selected.push(Arc::clone(word)),
            Some(Unrelated(_)) if id == "--follow" && files.len() == 1 && command.starts_with("git.log_") => {
                selected.push(Arc::clone(word))
            }
            Some(View | Unrelated(_)) => continue,
            Some(Refuse) | None => return Err(refused(command, if id.starts_with('-') { id } else { word })),
        }
        if id == "--" {
            selected.extend_from_slice(files);
        }
    }
    check_combination(&spec.name, &selected)?;
    *args = selected;
    Ok(())
}

/// A single toggle can supersede a default that would otherwise block the action.
/// Check the same pairs again at dispatch for values restored from history.
pub(crate) fn exclusive_switches(menu: &str) -> &'static [(&'static str, &'static str)] {
    match menu {
        "git.am" => &[("--keep", "--keep-non-patch")],
        "git.push" => &[("--force-with-lease", "--force")],
        "git.stash" | "git.stash_push" => &[("--include-untracked", "--all")],
        "git.cherry_pick" => &[("--ff", "-x"), ("--ff", "--edit"), ("--ff", "--signoff")],
        "git.revert" => &[("--edit", "--no-edit")],
        _ => &[],
    }
}

/// Saved arguments are in menu order. Keep the switch Git honors when both are present.
pub(crate) fn overrides(menu: &str) -> &'static [(&'static str, &'static str)] {
    match menu {
        "git.clone" => &[("--no-local", "--shared")],
        "git.shortlog" => &[("--summary", "--format="), ("--summary", "-w")],
        _ => &[],
    }
}

fn check_combination(menu: &str, args: &[Arc<str>]) -> CmdResult {
    let flags = split_files(args).0;
    let has = |arg: &str| flags.iter().any(|a| &**a == arg);
    let check = |a: &str, b: &str| {
        if has(a) && has(b) {
            return Err(CmdError::user(format!("Choose either {a} or {b}")));
        }
        Ok(())
    };
    for &(a, b) in exclusive_switches(menu) {
        check(a, b)?;
    }
    match menu {
        "git.am" | "git.fetch" => {
            let option = if menu == "git.am" { "-p" } else { "--jobs=" };
            if flags
                .iter()
                .filter_map(|a| a.strip_prefix(option))
                .any(|n| n.parse::<u32>().is_err())
            {
                return Err(CmdError::user(format!("{option} needs a non-negative number")));
            }
            Ok(())
        }
        "git.merge" => check("--ff-only", "--no-ff"),
        "git.rebase" | "git.cherry_pick" | "git.revert" => {
            // Older menus offered both merge strategies. Saved options can still select
            // them. The separate conflict preference --strategy-option=ours is safe here.
            if has("--strategy=ours") {
                return Err(CmdError::user(
                    "Clear --strategy=ours to avoid dropping replayed changes",
                ));
            }
            if has("--strategy=octopus") {
                return Err(CmdError::user(
                    "Clear --strategy=octopus to replay individual commits",
                ));
            }
            Ok(())
        }
        "git.stash_push" => check("--keep-index", "--no-keep-index"),
        "git.log_menu" | "git.log_refresh" => {
            check("--graph", "--reverse")?;
            check("--merges", "--no-merges")?;
            check("--sparse", "--dense")?;
            let search = |prefix: &str| flags.iter().any(|a| a.starts_with(prefix));
            if search("--graph-lane-limit=") && !has("--graph") {
                return Err(CmdError::user("Enable --graph or clear --graph-lane-limit"));
            }
            if search("-L") && !split_files(args).1.is_empty() {
                return Err(CmdError::user("Choose either -L or a file filter"));
            }
            if search("-G") && search("-S") {
                return Err(CmdError::user("Choose either -G or -S"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
