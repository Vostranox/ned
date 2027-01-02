// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Git command templates for help. Closed menus supply their opening defaults.
//! `{args}` expands all switches, `{args:A,B}` only A and B, and `{args-not:A,B}` the rest.
//! A prefix like `--author=` includes its value. Capitals stand for input read at run time.
//! `$` omits plumbing that leaves refs, the index and the work tree unchanged.

use std::rc::Rc;

use ned_core::cx::ReadCx;
use ned_core::menu;
use ned_core::registry::{RegisterError, Registrar};

use crate::commit::COMMIT_MENU;
use crate::log;
use crate::preview;

/// Command, menu (`""` for none), and newline-separated templates without `git`.
pub type Lines = (&'static str, &'static str, &'static str);

pub const LINES: &[Lines] = &[
    (
        "git.stage",
        "",
        "add -u -- FILES  (tracked files)\n\
         add -- FILES  (untracked files)\n\
         apply --cached -p0 -C3 --ignore-space-change -  (a hunk or the region, its patch on standard input)",
    ),
    ("git.stage_all", "", "add -u ."),
    ("git.stage_all_untracked", "", "add --all ."),
    (
        "git.stage_intent_to_add",
        "",
        "add -u -- FILES  (tracked files)\n\
         add --intent-to-add -- FILES  (untracked files)\n\
         apply --cached -p0 -C3 --ignore-space-change -  (a hunk or the region, its patch on standard input)",
    ),
    (
        "git.unstage",
        "",
        "restore --staged -- FILES\n\
         rm --cached --force -- FILES  (before the first commit)\n\
         reset HEAD -- .  (on the staged changes' heading, with -N during a merge)\n\
         apply --reverse --cached -p0 -C3 --ignore-space-change -  (a hunk or the region)",
    ),
    (
        "git.unstage_all",
        "",
        "reset HEAD -- .\n\
         reset -N HEAD -- .  (during a merge, keeping new files tracked)\n\
         rm --cached --force -- FILES  (before the first commit)",
    ),
    (
        "git.discard",
        "",
        "restore -- FILES  (unstaged changes of files)\n\
         restore --source=HEAD --staged --worktree -- FILES  (staged deletions and binary changes)\n\
         restore --staged -- FILES  (keeping local replacements)\n\
         rm --cached --force --quiet -- FILES  (staged additions, before deleting clean copies)\n\
         apply --reverse -p0 -C3 --ignore-space-change -  (a hunk or the region of the work tree)\n\
         apply --reverse --cached -p0 -C3 --ignore-space-change -  (a staged change, also undone in the work tree)",
    ),
    (
        "git.reverse",
        "",
        "apply --reverse -p0 -C3 --ignore-space-change -",
    ),
    ("git.apply", "", "apply -p0 -C3 --ignore-space-change -"),
    (
        "git.apply_3way",
        "",
        "apply --3way -p0 -C3 --ignore-space-change -",
    ),
    (
        "git.commit_insert_revision",
        "",
        "show -s --format=%h%x00%H%x00%s REV  (the newest copied revision)",
    ),
    ("git.commit_create", COMMIT_MENU, "commit {args}"),
    (
        "git.commit_extend",
        COMMIT_MENU,
        "commit --amend --no-edit {args}",
    ),
    ("git.commit_amend", COMMIT_MENU, "commit --amend {args}"),
    (
        "git.commit_reword",
        COMMIT_MENU,
        "commit --amend --only --allow-empty {args}",
    ),
    (
        "git.commit_fixup",
        COMMIT_MENU,
        "commit --fixup=COMMIT --no-edit {args}",
    ),
    (
        "git.commit_squash",
        COMMIT_MENU,
        "commit --squash=COMMIT --no-edit {args}",
    ),
    (
        "git.commit_alter",
        COMMIT_MENU,
        "commit --fixup=amend:COMMIT --edit {args}",
    ),
    (
        "git.commit_augment",
        COMMIT_MENU,
        "commit --squash=COMMIT --edit {args}",
    ),
    (
        "git.commit_revise",
        COMMIT_MENU,
        "commit --fixup=reword:COMMIT --edit {args-not:--all}",
    ),
    (
        "git.commit_instant_fixup",
        COMMIT_MENU,
        "commit --no-gpg-sign --fixup=COMMIT --no-edit {args}\n\
         rebase -i --no-autosquash --autostash --keep-empty COMMIT^",
    ),
    (
        "git.commit_instant_squash",
        COMMIT_MENU,
        "commit --no-gpg-sign --squash=COMMIT --no-edit {args}\n\
         rebase -i --no-autosquash --autostash --keep-empty COMMIT^",
    ),
    (
        "git.file_stage",
        "",
        "add -- FILE\nadd --force -- FILE  (an ignored file, after asking)",
    ),
    (
        "git.file_unstage",
        "",
        "restore --staged -- FILE\nrm --cached --force -- FILE  (before the first commit)",
    ),
    ("git.file_untrack", "", "rm --cached -- FILE"),
    ("git.file_rename", "", "mv FILE NEW"),
    ("git.file_delete", "", "rm -- FILE"),
    (
        "git.file_checkout",
        "",
        "restore --source REV --staged --worktree --overlay -- FILE",
    ),
    ("git.file_restore", "", "restore -- FILE"),
    (
        "git.checkout",
        "git.branch",
        "switch {args} BRANCH  (a branch to visit or track)\n\
         switch {args} --detach REV  (a tag, remote ref, commit or merge base)\n\
         checkout {args} REV --  (HEAD or branch shorthand such as @{-1} and @{upstream})",
    ),
    (
        "git.branch_checkout",
        "git.branch",
        "switch {args} BRANCH\n\
         switch {args} --track -c BRANCH refs/remotes/REMOTE/BRANCH  (a remote branch)\n\
         switch {args} -c BRANCH START  (a new name)",
    ),
    (
        "git.branch_and_checkout",
        "git.branch",
        "switch {args} -c NAME START\nstash branch NAME STASH  (a stash as START)",
    ),
    ("git.branch_create", "git.branch", "branch {args} -- NAME START"),
    (
        "git.branch_spinoff",
        "git.branch",
        "switch {args} --track -c NAME refs/heads/BRANCH\n\
         update-ref --stdin -m \"reset: moving to BASE\"  (verify NAME and move BRANCH back to BASE)",
    ),
    (
        "git.branch_spinout",
        "git.branch",
        "branch {args:--recurse-submodules} --track -- NAME refs/heads/BRANCH\n\
         switch {args} --track -c NAME refs/heads/BRANCH  (with uncommitted changes)\n\
         reset --keep BASE  (update-ref --stdin after a switch)",
    ),
    (
        "git.branch_rename",
        "",
        "branch --move -- OLD NEW\nbranch --move --force -- OLD NEW  (replace an existing branch, after asking)",
    ),
    (
        "git.branch_reset",
        "",
        "reset --hard TO  (the current branch)\nupdate-ref -m \"reset: moving to TO\" refs/heads/BRANCH TO TIP",
    ),
    (
        "git.branch_delete",
        "git.branch",
        "branch --delete -- BRANCH  (merged)\n\
         branch --delete --force -- BRANCH  (unmerged, after asking)\n\
         switch {args} --detach HEAD or switch {args} MAIN  (first, for the current branch)\n\
         push -v --progress --force-with-lease=refs/heads/BRANCH:COMMIT --delete REMOTE refs/heads/BRANCH  \
         (a remote branch)",
    ),
    // `checkout --orphan` accepts a start tree. `switch --orphan` does not.
    (
        "git.branch_orphan",
        "git.branch",
        "checkout {args} --orphan NAME START",
    ),
    (
        "git.checkout_remote_ref",
        "git.branch",
        "fetch --progress REMOTE REF\nswitch {args} --detach FETCH_HEAD",
    ),
    (
        "git.branch_shelve",
        "",
        "-c core.logAllRefUpdates=false update-ref refs/shelved/DATE-BRANCH TIP \"\"  (DATE its tip's commit date)\n\
         config --local --rename-section branch.BRANCH ned-shelved.DATE-BRANCH  (when configured)\n\
         branch --delete --force -- BRANCH",
    ),
    (
        "git.branch_unshelve",
        "",
        "-c core.logAllRefUpdates=false update-ref refs/heads/BRANCH TIP \"\"\n\
         config --local --rename-section ned-shelved.DATE-BRANCH branch.BRANCH  (when configured)\n\
         update-ref --stdin  (verify the branch and delete the shelved ref)",
    ),
    (
        "git.update_default_branch",
        "",
        "ls-remote --symref -- REMOTE HEAD\nfetch --progress --prune REMOTE  (after accepting a rename)\nremote set-head -- REMOTE NEW\nbranch --move -- OLD NEW\nbranch --set-upstream-to UPSTREAM -- BRANCH",
    ),
    (
        "git.branches_pick",
        "",
        "switch BRANCH --\nswitch --track -c LOCAL REMOTE/BRANCH --  (a remote branch without a local one)",
    ),
    ("git.merge_plain", "git.merge", "merge --no-edit {args} REV"),
    ("git.merge_editmsg", "git.merge", "merge --edit {args} REV"),
    ("git.merge_nocommit", "git.merge", "merge --no-commit {args} REV"),
    (
        "git.merge_squash",
        "git.merge",
        "merge --squash --no-overwrite-ignore {args-not:--no-ff} REV",
    ),
    (
        "git.merge_absorb",
        "git.merge",
        "merge --no-edit {args} BRANCH\nbranch --delete --force -- BRANCH",
    ),
    (
        "git.merge_dissolve",
        "git.merge",
        "switch TARGET\nmerge --no-edit {args} BRANCH\nbranch --delete --force -- BRANCH",
    ),
    ("git.merge_abort", "", "merge --abort"),
    (
        "git.mergetool",
        "git.mergetool",
        "mergetool --gui --no-prompt {args} -- FILE",
    ),
    (
        "git.rebase_onto_pushremote",
        "git.rebase",
        "rebase {args} REMOTE/BRANCH",
    ),
    ("git.rebase_onto_upstream", "git.rebase", "rebase {args} UPSTREAM"),
    ("git.rebase_branch", "git.rebase", "rebase {args} TARGET"),
    (
        "git.rebase_interactive",
        "git.rebase",
        "rebase -i {args-not:--interactive,-i} COMMIT^",
    ),
    (
        "git.rebase_subset",
        "git.rebase",
        "rebase {args} --onto BASE COMMIT^",
    ),
    (
        "git.rebase_edit_commit",
        "git.rebase",
        "rebase -i {args-not:--interactive,-i} COMMIT^  (its line made edit)",
    ),
    (
        "git.rebase_reword_commit",
        "git.rebase",
        "rebase -i {args-not:--interactive,-i} COMMIT^  (its line made reword)",
    ),
    (
        "git.rebase_remove_commit",
        "git.rebase",
        "rebase -i {args-not:--interactive,-i} COMMIT^  (its line made drop)",
    ),
    (
        "git.edit_line_commit",
        "git.rebase",
        "rebase -i {args-not:--interactive,-i} COMMIT^  (the commit of the line, made edit)",
    ),
    (
        "git.rebase_autosquash",
        "git.rebase",
        "rebase -i --autosquash --keep-empty {args-not:--interactive,-i,--autosquash,--keep-empty} BASE",
    ),
    ("git.rebase_continue", "", "rebase --continue"),
    ("git.rebase_skip", "", "rebase --skip"),
    ("git.rebase_edit", "", "rebase --edit-todo"),
    ("git.rebase_abort", "", "rebase --abort"),
    ("git.cherry_copy", "git.cherry_pick", "cherry-pick {args} COMMITS"),
    (
        "git.cherry_apply",
        "git.cherry_pick",
        "cherry-pick --no-commit {args} --do-walk COMMIT^!  (one step per commit)",
    ),
    (
        "git.cherry_harvest",
        "git.cherry_pick",
        "cherry-pick {args} COMMITS  (on the current branch)\n\
         update-ref -m \"moved N commits to BRANCH\" refs/heads/SOURCE COMMIT^ TIP  (or rebase \
         --onto COMMIT^ {args:--gpg-sign=} TIP -- SOURCE)",
    ),
    (
        "git.cherry_donate",
        "git.cherry_pick",
        "switch BRANCH\n\
         cherry-pick {args} COMMITS\n\
         update-ref -m \"moved N commits to BRANCH\" refs/heads/SOURCE COMMIT^ TIP  (or rebase \
         --onto COMMIT^ {args:--gpg-sign=} TIP -- SOURCE)\n\
         switch BACK",
    ),
    (
        "git.cherry_spinout",
        "git.cherry_pick",
        "branch NAME START\n\
         switch NAME\n\
         cherry-pick {args} COMMITS\n\
         update-ref -m \"moved N commits to NAME\" refs/heads/SOURCE COMMIT^ TIP  (or rebase \
         --onto COMMIT^ {args:--gpg-sign=} TIP -- SOURCE)\n\
         switch SOURCE",
    ),
    (
        "git.cherry_spinoff",
        "git.cherry_pick",
        "branch NAME START\n\
         switch NAME\n\
         cherry-pick {args} COMMITS\n\
         update-ref -m \"moved N commits to NAME\" refs/heads/SOURCE COMMIT^ TIP  (or rebase \
         --onto COMMIT^ {args:--gpg-sign=} TIP -- SOURCE)",
    ),
    (
        "git.sequencer_continue",
        "",
        "cherry-pick --continue  (revert --continue while reverting)\n\
         cherry-pick --quit  (or revert --quit for a no-commit range)\n\
         cherry-pick --no-commit --do-walk COMMIT^!  (or revert for each remaining step)",
    ),
    (
        "git.sequencer_skip",
        "",
        "cherry-pick --skip  (revert --skip while reverting)\n\
         restore --staged --worktree --no-recurse-submodules --source TREE -- FILES  (with a saved index)\n\
         cherry-pick --quit  (or revert --quit after restoring the index)\n\
         cherry-pick --no-commit --do-walk COMMIT^!  (or revert for each remaining step)",
    ),
    (
        "git.sequencer_abort",
        "",
        "cherry-pick --abort  (revert --abort while reverting)",
    ),
    ("git.revert_and_commit", "git.revert", "revert {args} COMMITS"),
    (
        "git.revert_no_commit",
        "git.revert",
        "revert --no-commit {args} --do-walk COMMIT^!  (one step per commit)",
    ),
    ("git.reset_mixed", "", "reset --mixed REV --"),
    ("git.reset_soft", "", "reset --soft REV --"),
    ("git.reset_hard", "", "reset --hard REV --"),
    ("git.reset_keep", "", "reset --keep REV --"),
    // Keep the pathspec. A whole-index reset would also end the current operation.
    ("git.reset_index", "", "reset REV -- ."),
    ("git.reset_worktree", "", "restore --source REV --worktree -- ."),
    ("git.reset_quickly", "", "reset --mixed REV --"),
    (
        "git.fetch_push_remote",
        "git.fetch",
        "fetch --progress {args} REMOTE",
    ),
    (
        "git.fetch_upstream",
        "git.fetch",
        "fetch --progress {args} REMOTE",
    ),
    (
        "git.fetch_elsewhere",
        "git.fetch",
        "fetch --progress {args} REMOTE",
    ),
    ("git.fetch_all", "git.fetch", "fetch --progress {args} --all"),
    (
        "git.fetch_branch",
        "git.fetch",
        "fetch --progress {args} REMOTE SOURCE",
    ),
    (
        "git.fetch_refspec",
        "git.fetch",
        "fetch --progress {args} REMOTE REFSPEC",
    ),
    (
        "git.fetch_modules",
        "git.fetch",
        "submodule foreach --recursive git fetch --all --progress --no-recurse-submodules {args}",
    ),
    (
        "git.pull_push_remote",
        "git.pull",
        "pull --progress {args} REMOTE refs/heads/BRANCH",
    ),
    (
        "git.pull_upstream",
        "git.pull",
        "pull --progress {args} REMOTE BRANCH",
    ),
    (
        "git.pull_elsewhere",
        "git.pull",
        "pull --progress {args} REMOTE refs/heads/BRANCH",
    ),
    (
        "git.push_push_remote",
        "git.push",
        "push -v --progress {args} REMOTE refs/heads/BRANCH:refs/heads/BRANCH",
    ),
    (
        "git.push_upstream",
        "git.push",
        "push -v --progress {args} REMOTE refs/heads/BRANCH:MERGE  (to the upstream)\n\
         push -v --progress {args} --set-upstream REMOTE refs/heads/BRANCH:refs/heads/TARGET  (without one, \
         which it sets)",
    ),
    (
        "git.push_elsewhere",
        "git.push",
        "push -v --progress {args} REMOTE refs/heads/BRANCH:refs/heads/TARGET",
    ),
    (
        "git.push_other",
        "git.push",
        "push -v --progress {args} REMOTE SOURCE:refs/heads/TARGET",
    ),
    (
        "git.push_refspecs",
        "git.push",
        "push -v --progress {args} -- REMOTE REFSPECS",
    ),
    (
        "git.push_matching",
        "git.push",
        "push -v --progress {args} REMOTE :",
    ),
    (
        "git.push_tag",
        "git.push",
        "push -v --progress {args} REMOTE refs/tags/TAG",
    ),
    (
        "git.push_tags",
        "git.push",
        "push -v --progress {args} --tags REMOTE",
    ),
    (
        "git.push_notes",
        "git.push",
        "push -v --progress {args} REMOTE refs/notes/NAME",
    ),
    ("git.remote_add", "git.remote", "remote add {args} -- NAME URL"),
    ("git.remote_rename", "", "remote rename -- OLD NEW"),
    ("git.remote_remove", "", "remote remove -- REMOTE"),
    ("git.remote_prune", "", "remote prune -- REMOTE"),
    (
        "git.remote_prune_refspecs",
        "",
        "config --local --fixed-value --unset-all remote.REMOTE.fetch REFSPEC\n\
         update-ref --stdin  (delete the stale refs)\n\
         config --local --fixed-value --replace-all remote.REMOTE.fetch DEFAULT REFSPEC  (restore the default)\n\
         remote remove -- REMOTE  (when all are stale, after asking)",
    ),
    (
        "git.remote_unshallow",
        "",
        "fetch --progress --unshallow [--refmap=] REMOTE [REFSPEC]\n\
         config --local --fixed-value --replace-all remote.REMOTE.fetch DEFAULT REFSPEC  (after a successful fetch, if agreed)",
    ),
    (
        "git.stash_both",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (STASH made as git stash push {args} makes it)\nrestore --source=HEAD --worktree --pathspec-from-file=- --pathspec-file-nul\nrestore --source=HEAD --staged --pathspec-from-file=- --pathspec-file-nul",
    ),
    (
        "git.stash_index",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (the staged changes, as git stash push --staged makes it)\napply --reverse --cached --whitespace=nowarn -\napply --reverse --whitespace=nowarn -",
    ),
    (
        "git.stash_worktree",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (the unstaged changes)\nrestore --worktree --pathspec-from-file=- --pathspec-file-nul",
    ),
    (
        "git.stash_keep_index",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (as git stash push --keep-index {args} makes it)\nrestore --worktree --pathspec-from-file=- --pathspec-file-nul",
    ),
    (
        "git.stash_finish_cleanup",
        "",
        "restore --source=HEAD --worktree --pathspec-from-file=- --pathspec-file-nul\nrestore --source=HEAD --staged --pathspec-from-file=- --pathspec-file-nul  (verified saved files)\nrestore --worktree --pathspec-from-file=- --pathspec-file-nul  (when keeping the index)",
    ),
    (
        "git.snapshot_both",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (as git stash create makes it; nothing is reset)",
    ),
    (
        "git.snapshot_index",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (the staged changes; nothing is reset)",
    ),
    (
        "git.snapshot_worktree",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/stash STASH  (the unstaged changes; nothing is reset)",
    ),
    ("git.stash_push", "git.stash_push", "stash push {args}"),
    (
        "git.stash_apply",
        "",
        "stash apply --index STASH_OID\n\
         -c stash.index=false stash apply STASH_OID  (retry if restoring the index failed without new conflicts)",
    ),
    (
        "git.stash_pop",
        "",
        "stash apply --index STASH_OID\n\
         stash drop STASH  (checked entry, only after success with --index)\n\
         -c stash.index=false stash apply STASH_OID  (retry without new conflicts, keeping the stash)",
    ),
    (
        "git.stash_drop",
        "",
        "stash drop STASH\n\
         update-ref --no-deref --stdin  (delete refs/stash after checking its last entry)\n\
         update-ref --no-deref -d refs/stash OLD  (all stashes on the heading)",
    ),
    ("git.stash_clear", "", "update-ref --no-deref -d refs/stash OLD"),
    (
        "git.stash_branch",
        "",
        "stash branch -- NAME STASH_OID\nstash drop STASH  (checked entry, only after success)",
    ),
    (
        "git.stash_branch_here",
        "",
        "switch -c NAME\nstash apply --index STASH_OID\n\
         -c stash.index=false stash apply STASH_OID  (retry if restoring the index failed without new conflicts)",
    ),
    (
        "git.stash_format_patch",
        "",
        "stash show -p --binary --include-untracked STASH_OID  (saved to a file)",
    ),
    ("git.tag_create", "git.tag", "tag {args} [-m MESSAGE] -- NAME REV"),
    (
        "git.tag_release",
        "git.tag",
        "tag {args} [-m MESSAGE] -- NAME COMMIT  (HEAD when reading the release subject)",
    ),
    ("git.tag_delete", "", "tag --delete -- NAME"),
    (
        "git.tag_prune",
        "",
        "update-ref --stdin  (delete each local-only tag at its listed object)\npush -v --progress --force-with-lease=refs/tags/TAG:OID --delete REMOTE refs/tags/TAG",
    ),
    (
        "git.notes_edit",
        "git.notes",
        "notes {args:--ref=} edit {args:--dry-run} COMMIT",
    ),
    (
        "git.notes_remove",
        "git.notes",
        "notes {args:--ref=} remove {args:--dry-run} COMMIT",
    ),
    (
        "git.notes_merge",
        "git.notes",
        "notes {args:--ref=} merge {args:--dry-run} {args:--strategy=} -- REF",
    ),
    ("git.notes_merge_commit", "", "notes merge --commit"),
    ("git.notes_merge_abort", "", "notes merge --abort"),
    (
        "git.notes_prune",
        "git.notes",
        "notes {args:--ref=} prune {args:--dry-run}",
    ),
    ("git.worktree_checkout", "", "worktree add PATH REV"),
    ("git.worktree_branch", "", "worktree add -b NAME PATH START"),
    ("git.worktree_list", "", "worktree list --verbose"),
    ("git.worktree_lock", "", "worktree lock -- PATH"),
    ("git.worktree_unlock", "", "worktree unlock -- PATH"),
    ("git.worktree_repair", "", "worktree repair -- PATH"),
    ("git.worktree_prune", "", "worktree prune --expire now"),
    ("git.worktree_move", "", "worktree move FROM TO"),
    (
        "git.worktree_delete",
        "",
        "worktree remove PATH  (--force with changes, after asking)",
    ),
    (
        "git.worktree_add_sparse",
        "git.worktree",
        "worktree add --no-checkout PATH REV  (existing branch, tag or commit)\nworktree add --no-checkout -b NAME PATH COMMIT  (new branch)\n-C PATH sparse-checkout set {args:--cone,--no-cone} --stdin\n-C PATH checkout",
    ),
    (
        "git.submodule_add",
        "git.submodule",
        "submodule add --progress {args:--force} -- URL PATH\nsubmodule absorbgitdirs -- PATH",
    ),
    (
        "git.submodule_register",
        "git.submodule",
        "submodule init -- MODULES",
    ),
    (
        "git.submodule_populate",
        "git.submodule",
        "submodule update --init --progress {args-not:--all} -- MODULES",
    ),
    (
        "git.submodule_update",
        "git.submodule",
        "submodule update --progress {args-not:--all} -- MODULES",
    ),
    (
        "git.submodule_synchronize",
        "git.submodule",
        "submodule sync {args:--recursive} -- MODULES",
    ),
    (
        "git.submodule_unpopulate",
        "git.submodule",
        "submodule deinit {args:--force} -- MODULES",
    ),
    (
        "git.submodule_remove",
        "git.submodule",
        "submodule absorbgitdirs -- MODULES\nsubmodule deinit {args:--force} -- MODULES\nrm {args:--force} -- MODULES",
    ),
    (
        "git.submodule_update_all",
        "git.submodule",
        "submodule update --init --recursive {args-not:--recursive,--all} --progress",
    ),
    (
        "git.submodule_foreach",
        "git.submodule",
        "submodule foreach {args:--recursive} COMMAND",
    ),
    (
        "git.subtree_add",
        "git.subtree_import",
        "subtree add {args} REPOSITORY REF",
    ),
    (
        "git.subtree_add_commit",
        "git.subtree_import",
        "subtree add {args} COMMIT",
    ),
    (
        "git.subtree_merge",
        "git.subtree_import",
        "subtree merge {args} COMMIT",
    ),
    (
        "git.subtree_pull",
        "git.subtree_import",
        "subtree pull {args} REPOSITORY REF",
    ),
    (
        "git.subtree_push",
        "git.subtree_export",
        "subtree push {args} REPOSITORY REF",
    ),
    (
        "git.subtree_split",
        "git.subtree_export",
        "subtree split {args} COMMIT",
    ),
    (
        "git.patch_create",
        "git.patch_create",
        "format-patch RANGE {args}",
    ),
    ("git.patch_apply", "git.patch_apply", "apply {args} FILE"),
    ("git.am_apply_patches", "git.am", "am {args} FILES"),
    ("git.am_apply_maildir", "git.am", "am {args} MAILDIR"),
    ("git.am_continue", "", "am --continue"),
    ("git.am_skip", "", "am --skip"),
    ("git.am_abort", "", "am --abort"),
    ("git.bisect_start", "git.bisect", "bisect start {args} BAD GOOD"),
    ("git.bisect_run", "", "bisect run SHELL -c COMMAND"),
    ("git.bisect_bad", "", "bisect bad"),
    ("git.bisect_good", "", "bisect good"),
    ("git.bisect_mark", "", "bisect TERM [COMMIT]"),
    ("git.bisect_skip", "", "bisect skip"),
    ("git.bisect_reset", "", "bisect reset"),
    ("git.init", "", "init  (in the directory read)"),
    (
        "git.clone_regular",
        "git.clone",
        "clone --progress {args} -- URL DIRECTORY",
    ),
    (
        "git.clone_shallow",
        "git.clone",
        "clone --progress --depth=1 {args} -- URL DIRECTORY  (--depth=1 unless the menu gives --depth=)",
    ),
    (
        "git.clone_shallow_since",
        "git.clone",
        "clone --progress --shallow-since=DATE {args} -- URL DIRECTORY",
    ),
    (
        "git.clone_shallow_exclude",
        "git.clone",
        "clone --progress --shallow-exclude=REV {args} -- URL DIRECTORY",
    ),
    (
        "git.clone_sparse",
        "git.clone",
        "clone --progress --no-checkout {args} -- URL DIRECTORY\n-C DIRECTORY sparse-checkout init --cone\n-C DIRECTORY checkout  (with a commit to check out)",
    ),
    (
        "git.clone_bare",
        "git.clone",
        "clone --progress --bare {args} -- URL DIRECTORY",
    ),
    (
        "git.clone_mirror",
        "git.clone",
        "clone --progress --mirror {args} -- URL DIRECTORY",
    ),
    (
        "git.gitignore_topdir",
        "",
        "add --force -- .gitignore  (the rule added to it)",
    ),
    (
        "git.gitignore_subdir",
        "",
        "add --force -- DIR/.gitignore  (the rule added to it)",
    ),
    ("git.skip_worktree", "", "update-index --skip-worktree -- FILE"),
    (
        "git.no_skip_worktree",
        "",
        "update-index --no-skip-worktree -- FILE",
    ),
    (
        "git.assume_unchanged",
        "",
        "update-index --assume-unchanged -- FILE",
    ),
    (
        "git.no_assume_unchanged",
        "",
        "update-index --no-assume-unchanged -- FILE",
    ),
    (
        "git.wip_commit",
        "git.stash",
        "update-ref --create-reflog -m MESSAGE refs/wip/index/refs/heads/BRANCH COMMIT  (and refs/wip/wtree/…)",
    ),
    (
        "git.run",
        "",
        "ARGUMENTS  (read from the user, at the top of the work tree)",
    ),
    (
        "git.run_git",
        "",
        "ARGUMENTS  (read from the user, at the top of the work tree)",
    ),
    (
        "git.run_git_here",
        "",
        "-C DIRECTORY ARGUMENTS  (read from the user)",
    ),
    (
        "git.menu_variable",
        "",
        "config --local --replace-all VARIABLE VALUE\n\
         config --local --unset-all VARIABLE  (no value; when the repository's configuration sets it)\n\
         config --local --add VARIABLE VALUE  (each value of a variable of several)",
    ),
    (
        "git.run_git_gui",
        "",
        "gui  (in its own window: `$` does not list it)",
    ),
    (
        "git.compare_stage",
        "",
        "hash-object -w --path FILE --stdin\nupdate-index --cacheinfo MODE,OBJECT,FILE  (each edit of the index's side)",
    ),
    (
        "git.sparse_checkout_enable",
        "git.sparse_checkout",
        "sparse-checkout init --cone {args}",
    ),
    (
        "git.sparse_checkout_set",
        "git.sparse_checkout",
        "sparse-checkout set --cone {args} --stdin  (directories on standard input)",
    ),
    (
        "git.sparse_checkout_add",
        "git.sparse_checkout",
        "sparse-checkout init --cone {args}  (first, outside a sparse checkout)\nsparse-checkout add --stdin",
    ),
    ("git.sparse_checkout_reapply", "", "sparse-checkout reapply"),
    ("git.sparse_checkout_disable", "", "sparse-checkout disable"),
    (
        "git.commit_absorb",
        "git.commit_absorb_menu",
        "add -u .  (with nothing staged, after asking)\nabsorb {args} -b BASE  (git-absorb)",
    ),
    (
        "git.commit_autofixup",
        "git.commit_autofixup_menu",
        "autofixup {args} BASE  (git-autofixup)",
    ),
    (
        "git.commit_absorb_modules",
        COMMIT_MENU,
        "commit --fixup=COMMIT {args} --only -- MODULE  (a staged module uses its own index without --only)",
    ),
    (
        "git.reshelve_since",
        "git.rebase",
        "filter-branch --original NAMESPACE -d DIR --env-filter SCRIPT [--commit-filter SCRIPT] BRANCH [^PARENT...] --  (commit-tree {args:--gpg-sign=} when signing, dates a minute apart)",
    ),
    (
        "git.repository_hygiene",
        "",
        "config --local core.untrackedCache true\nupdate-index --untracked-cache\n\
         config --local core.fsmonitor true\ncommit-graph write --reachable --changed-paths  (each one asked)",
    ),
    (
        "git.pull_into_upstream",
        "",
        "fetch --progress REMOTE refs/heads/BRANCH:refs/heads/UPSTREAM  (the upstream's upstream)",
    ),
];

/// Commands that run no git command of their own.
pub const SHOWS: &[&str] = &[
    "git.am",
    "git.bisect",
    "blame.copy_hash",
    "git.blame_copy_short_hash",
    "blame.line_toggle",
    "git.blame_menu",
    "git.blame_next_chunk",
    "git.blame_previous_chunk",
    "git.blame_quit",
    "git.blame_removal",
    "git.blame_reverse",
    "git.blame_show_commit",
    "git.blame_toggle",
    "git.blame_visit",
    "git.blob_next",
    "git.blob_previous",
    "git.blob_visit_file",
    "git.branch",
    "git.branch_configure",
    "git.cherry",
    "git.cherry_pick",
    "git.clone",
    "git.commit",
    "git.commit_absorb_menu",
    "git.commit_autofixup_menu",
    "git.commit_next_message",
    "git.commit_previous_message",
    "git.commit_signoff",
    "git.commit_toggle_diff",
    "git.compare",
    "git.compare_commit",
    "git.compare_dwim",
    "git.compare_range",
    "git.compare_staged",
    "git.compare_stash",
    "git.compare_unstaged",
    "git.compare_worktree",
    "git.conflict_keep_all",
    "git.conflict_keep_base",
    "git.conflict_keep_both",
    "git.conflict_keep_current",
    "git.conflict_keep_lower",
    "git.conflict_keep_upper",
    "git.copy_hash",
    "git.copy_section_value",
    "git.copy_short_hash",
    "git.describe_section",
    "git.diff",
    "git.diff_buffer_file",
    "git.diff_dwim",
    "git.diff_flip_revs",
    "git.diff_paths",
    "git.diff_range",
    "git.diff_refresh",
    "git.diff_refresh_buffer",
    "git.diff_save_defaults",
    "git.diff_set_defaults",
    "git.diff_staged",
    "git.diff_switch_range_type",
    "git.diff_toggle_file_filter",
    "git.diff_toggle_fontify_hunk",
    "git.diff_toggle_refine_hunk",
    "git.diff_unstaged",
    "git.diff_worktree",
    "git.diff_worktree_revision",
    "git.dispatch",
    "git.display_repository_buffer",
    "git.fetch",
    "git.file_dispatch",
    "git.find_file",
    "git.gitignore",
    "git.gitignore_gitdir",
    "git.gitignore_global",
    "git.jump_to_assume_unchanged",
    "git.jump_to_ignored",
    "git.jump_to_section",
    "git.jump_to_skip_worktree",
    "git.jump_to_staged",
    "git.jump_to_stashes",
    "git.jump_to_tracked",
    "git.jump_to_unpulled_from_pushremote",
    "git.jump_to_unpulled_from_upstream",
    "git.jump_to_unpushed_to_pushremote",
    "git.jump_to_unpushed_to_upstream",
    "git.jump_to_unstaged",
    "git.jump_to_untracked",
    "git.log",
    "git.log_all",
    "git.log_all_branches",
    "git.log_branches",
    "git.log_buffer_file",
    "git.log_current",
    "git.log_double_limit",
    "git.log_file",
    "git.log_half_limit",
    "git.log_line",
    "git.log_matching_branches",
    "git.log_matching_tags",
    "git.log_menu",
    "git.log_merged",
    "git.log_other",
    "git.log_refresh",
    "git.log_refresh_buffer",
    "git.log_related",
    "git.log_save_defaults",
    "git.log_select_pick",
    "git.log_select_quit",
    "git.log_set_defaults",
    "git.log_toggle_limit",
    "git.log_trace",
    "git.margin_cycle_style",
    "git.margin_toggle",
    "git.margin_toggle_details",
    "git.margin_toggle_shortstat",
    "git.mark",
    "git.merge",
    "git.merge_preview",
    "git.notes",
    "git.patch",
    "git.patch_save",
    "git.preview",
    "git.process_buffer",
    "git.process_kill",
    "git.pull",
    "git.push",
    "git.quit",
    "git.quit_kill",
    "git.quit_kill_all",
    "git.rebase",
    "git.rebase_alter",
    "git.rebase_break",
    "git.rebase_drop",
    "git.rebase_edit_line",
    "git.rebase_exec",
    "git.rebase_fixup",
    "git.rebase_insert",
    "git.rebase_kill_line",
    "git.rebase_label",
    "git.rebase_merge",
    "git.rebase_merge_toggle_editmsg",
    "git.rebase_move_down",
    "git.rebase_move_up",
    "git.rebase_noop",
    "git.rebase_pick",
    "git.rebase_reset",
    "git.rebase_reword",
    "git.rebase_show_commit",
    "git.rebase_show_or_scroll_down",
    "git.rebase_show_or_scroll_up",
    "git.rebase_squash",
    "git.rebase_squish",
    "git.rebase_update_ref",
    "git.reflog_current",
    "git.reflog_head",
    "git.reflog_other",
    "git.refresh",
    "git.refs_commit_count",
    "git.remote",
    "git.remote_configure",
    "git.request_pull",
    "git.reset",
    "git.revert",
    "git.run_gitk",
    "git.run_gitk_all",
    "git.run_gitk_branches",
    "git.run_shell",
    "git.section_level_1",
    "git.section_level_2",
    "git.section_level_3",
    "git.section_level_4",
    "git.section_next",
    "git.section_previous",
    "git.shortlog",
    "git.shortlog_range",
    "git.shortlog_since",
    "git.show_commit",
    "git.show_refs",
    "git.show_refs_current",
    "git.show_refs_head",
    "git.show_refs_other",
    "git.sparse_checkout",
    "git.staging",
    "git.stash",
    "git.stash_list",
    "git.stash_pick",
    "git.stash_show",
    "git.status",
    "git.status_dwim",
    "git.status_jump",
    "git.status_pick",
    "git.submodule",
    "git.submodule_list",
    "git.subtree",
    "git.switch_repo",
    "git.tag",
    "git.toggle_buffer_lock",
    "git.unmark",
    "git.unmark_all",
    "git.visit",
    "git.visit_other",
    "git.visit_worktree",
    "git.worktree",
    "git.worktree_status",
];

fn lines_of(command: &str) -> Option<(&'static str, &'static str)> {
    LINES
        .iter()
        .find(|(name, ..)| *name == command)
        .map(|&(_, menu, lines)| (menu, lines))
}

pub(crate) fn menu_of(command: &str) -> Option<&'static str> {
    lines_of(command).map(|(menu, _)| menu)
}

fn named(arg: &str, names: &str) -> bool {
    names
        .split(',')
        .any(|name| arg == name || (name.ends_with('=') && arg.starts_with(name)))
}

pub fn expand(template: &str, args: &[String]) -> String {
    let mut words: Vec<String> = Vec::new();
    for word in template.split(' ') {
        match switches_of(word, args) {
            Some(chosen) => words.extend(chosen.into_iter().map(quoted)),
            None => words.push(word.to_owned()),
        }
    }
    words.join(" ")
}

fn switches_of<'a>(word: &str, args: &'a [String]) -> Option<Vec<&'a str>> {
    let spec = word.strip_prefix('{')?.strip_suffix('}')?;
    let (keep, names) = match spec.split_once(':') {
        None if spec == "args" => (true, None),
        Some(("args", names)) => (true, Some(names)),
        Some(("args-not", names)) => (false, Some(names)),
        _ => return None,
    };
    let chosen = args
        .iter()
        .filter(|arg| names.is_none_or(|names| named(arg, names) == keep))
        .map(String::as_str);
    Some(chosen.collect())
}

pub(crate) fn quoted(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=.,:/@+%^~{}".contains(c));
    if plain {
        arg.to_owned()
    } else {
        ned_core::shell::ShellKind::Posix.quote(arg)
    }
}

pub fn lines(command: &str, args: &[String]) -> Option<Vec<String>> {
    let (_, lines) = lines_of(command)?;
    let lines = if command == "git.clone_sparse" && args.iter().any(|a| a == "--recurse-submodules") {
        "clone --progress --sparse {args} -- URL DIRECTORY"
    } else {
        lines
    };
    let stop;
    let args = if matches!(command, "git.merge_editmsg" | "git.merge_nocommit") {
        stop = crate::merge::stop_args(args.to_vec())?;
        &stop[..]
    } else {
        args
    };
    Some(
        lines
            .lines()
            .map(|line| {
                let line = if command == "git.worktree_add_sparse" {
                    expand(line, &[crate::worktree::sparse_mode(args).to_owned()])
                } else {
                    expand(line, args)
                };
                format!("git {line}")
            })
            .collect(),
    )
}

const SWITCH_NOTE: &str = "\nWhile a merge, rebase, am, cherry-pick or revert is in progress, `git switch` refuses \
                           to leave it: `git checkout` runs then, with `-b` for `-c`.\n";

fn note(
    rcx: &ReadCx<'_>,
    keys: &mut ned_core::keymap::describe::KeyNames<'_>,
    name: &str,
    menus: &[Rc<menu::MenuSpec>],
) -> Option<String> {
    let (menu, _) = lines_of(name)?;
    let ed = rcx.editor();
    let top = menu::engine::top_for_help(ed);
    let shortcut = top.and_then(|m| crate::arguments::shortcut_args(&m.spec.name, name));
    let open = top.filter(|m| m.spec.name.as_ref() == menu || crate::arguments::declared(&m.spec.name, name));
    let menu = if shortcut.is_some() {
        ""
    } else {
        open.map(|m| &*m.spec.name).unwrap_or(menu)
    };
    let known = if menu.is_empty() {
        Some(shortcut.unwrap_or_default())
    } else if let Some(spec) = open
        .map(|m| &m.spec)
        .or_else(|| menus.iter().find(|s| &*s.name == menu))
    {
        let mut args = open.map_or_else(
            || menu::engine::value_of(ed, &rcx.services().store, spec),
            |m| m.args.clone(),
        );
        if let Err(err) = crate::arguments::for_editor(ed, spec, name, &mut args) {
            return Some(err.to_string());
        }
        Some(args.iter().map(ToString::to_string).collect())
    } else {
        None
    };
    let args = match &known {
        Some(args) => args.clone(),
        None if menu == log::LOG_MENU => log::DEFAULT_ARGS.iter().map(|a| (*a).to_owned()).collect(),
        None => Vec::new(),
    };
    let concrete = (open.is_some() || menu == COMMIT_MENU)
        .then(|| preview::command_lines(ed, name, &args))
        .flatten()
        .map(|lines| lines.iter().map(|l| format!("git {l}")).collect());
    let lines = match concrete {
        Some(lines) => lines,
        None => lines(name, &args)?,
    };
    let mut text = String::from(if lines.len() == 1 {
        "It runs this git command:\n"
    } else {
        "It runs these git commands:\n"
    });
    for line in &lines {
        text.push_str("\n  ");
        text.push_str(line);
    }
    text.push('\n');
    if lines
        .iter()
        .any(|line| line.split(' ').any(|word| word == "switch"))
    {
        text.push_str(SWITCH_NOTE);
    }
    if !menu.is_empty() {
        let switches = if known.is_some() {
            format!("\nThe switches are those of the {menu} menu as they are now.\n")
        } else {
            format!("\nThe {menu} menu's switches join them once it has opened.\n")
        };
        text.push_str(&switches);
    }
    text.push_str(&keys.substitute(
        "\n`\\[git.process_buffer]` (git.process_buffer) lists each git command that ran, with its output.",
    ));
    Some(text)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::help::define_command_note(reg, note);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_magit_command_says_what_it_runs() {
        let catalogue = include_str!("../../../runtime/lua/meta/commands.gen.lua");
        let commands: Vec<&str> = catalogue
            .lines()
            .filter_map(|line| line.strip_prefix("---| \"")?.split('"').next())
            .filter(|name| name.starts_with("git."))
            // Gutter commands share the prefix but are outside the Magit command set.
            .filter(|name| {
                !["git.hunk_", "git.peek_", "git.gutter_"]
                    .iter()
                    .any(|p| name.starts_with(p))
            })
            .collect();
        assert!(commands.len() > 300, "the catalogue lists the magit commands");
        for command in commands {
            let listed = lines_of(command).is_some() || SHOWS.contains(&command);
            assert!(
                listed,
                "{command} has no git lines and is not among the commands that show"
            );
        }
        let mut names = rustc_hash::FxHashSet::default();
        for &(name, ..) in LINES {
            assert!(names.insert(name), "{name} is listed twice");
            assert!(catalogue.contains(&format!("\"{name}\"")), "{name} is no command");
        }
        for &name in SHOWS {
            assert!(names.insert(name), "{name} is listed twice");
        }
    }
}
