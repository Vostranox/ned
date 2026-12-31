-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Commit, diff, log, file and blame menus.

ned.menu.define {
  name = "git.commit",
  title = "Commit",
  switches = {
    { "-a", "--all", "Stage all modified and deleted files" },
    { "-e", "--allow-empty", "Allow empty commit" },
    { "-v", "--verbose", "Show diff in the message editor" },
    { "-h", "--no-verify", "Skip pre-commit and commit-msg hooks (also pre-rebase)" },
    { "-R", "--reset-author", "Claim authorship and reset author date", exclusive = "author" },
    { "+s", "--signoff", "Add Signed-off-by trailer", detail = 6 },
  },
  options = {
    { "-A", "--author=", "Override the author (instant actions keep the target's)", source = "git-people", exclusive = "author" },
    { "-D", "--date=", "Override the author date", detail = 7 },
    { "-S", "--gpg-sign=", "Sign using gpg", detail = 5, source = "git-signing-keys" },
    { "-C", "--reuse-message=", "Reuse commit message and author (except Extend/Reword)", source = "git-recent-revisions", exclusive = "message" },
    { "-c", "--reedit-message=", "Reedit commit message, reuse author (except Extend/Reword)", source = "git-recent-revisions", exclusive = "message" },
  },
  groups = {
    { title = "Create",
      { "c", "Commit", command = "git.commit_create" } },
    { title = "Edit HEAD", when = "git_has_head",
      { "e", "Extend", command = "git.commit_extend" },
      { "a", "Amend", command = "git.commit_amend" },
      { "w", "Reword", command = "git.commit_reword" } },
    { title = "Edit",
      { "f", "Fixup", command = "git.commit_fixup" },
      { "s", "Squash", command = "git.commit_squash" },
      { "A", "Alter", command = "git.commit_alter" },
      { "n", "Augment", command = "git.commit_augment" },
      { "W", "Revise", command = "git.commit_revise" } },
    { title = "Edit and rebase", when = "git_has_head",
      { "F", "Instant fixup", command = "git.commit_instant_fixup" },
      { "S", "Instant squash", command = "git.commit_instant_squash" } },
    { title = "Spread across commits", when = "git_has_head",
      { "x", "Modified files", command = "git.commit_autofixup", detail = 6 },
      { "X", "Updated modules since base", command = "git.commit_absorb_modules", detail = 6 } },
  },
}

local diff_switches = {
  { "-b", "--ignore-space-change", "Ignore whitespace changes" },
  { "-w", "--ignore-all-space", "Ignore all whitespace" },
  { "-W", "--function-context", "Show surrounding functions" },
  { "-M", "-M", "Detect renames" },
  { "-C", "-C", "Detect copies", detail = 5 },
  { "-H", "--find-copies-harder", "Find copies of unchanged files", detail = 5 },
  { "-s", "--stat", "Show stats" },
}

local diff_options = {
  { "-i", "--ignore-submodules=", "Ignore submodules", choices = { "untracked", "dirty", "all", "none" } },
  { "-U", "--unified=", "Context lines" },
  { "-A", "--diff-algorithm=", "Diff algorithm", choices = { "default", "minimal", "patience", "histogram" } },
  { "--", "--", "Limit to files", files = true, source = "git-files" },
}

-- Match DiffArgs::git_default. ned already passes --no-ext-diff.
local diff_value = { "--stat" }

ned.menu.define {
  name = "git.diff",
  title = "Diff",
  value = diff_value,
  switches = diff_switches,
  options = diff_options,
  groups = {
    { title = "Actions",
      { "d", "Diff at point", command = "git.diff_dwim" },
      { "r", "Diff range", command = "git.diff_range" },
      { "p", "Diff paths", command = "git.diff_paths" },
      { "u", "Diff unstaged", command = "git.diff_unstaged" },
      { "s", "Diff staged", command = "git.diff_staged" },
      { "w", "Diff worktree", command = "git.diff_worktree" },
      { "W", "Diff worktree and revision", command = "git.diff_worktree_revision" } },
    -- Use a second column to stay within ui.menu_rows.
    { { "c", "Show commit", command = "git.show_commit" },
      { "t", "Show stash", command = "git.stash_show" } },
  },
}

ned.menu.define {
  name = "git.diff_refresh",
  title = "Diff refresh",
  value = diff_value,
  switches = diff_switches,
  options = diff_options,
  groups = {
    { title = "Refresh", inapt = "git_no_diff_args",
      { "g", "buffer", command = "git.diff_refresh_buffer" },
      { "s", "buffer and set defaults", command = "git.diff_set_defaults" },
      { "w", "buffer and save defaults", command = "git.diff_save_defaults" } },
    { title = "Toggle",
      { "t", "hunk refinement", command = "git.diff_toggle_refine_hunk", inapt = "git_no_hunk_highlighting" },
      { "T", "syntax highlighting", command = "git.diff_toggle_fontify_hunk", inapt = "git_no_hunk_highlighting" },
      { "F", "file filter", command = "git.diff_toggle_file_filter", inapt = "git_no_file_filter" },
      { "b", "buffer lock", command = "git.toggle_buffer_lock", inapt = "git_no_buffer_lock" } },
    { title = "Do", inapt = "git_no_diff_range",
      { "r", "switch range type", command = "git.diff_switch_range_type" },
      { "f", "flip revisions", command = "git.diff_flip_revs" } },
  },
}

local log_filters = require("ned.git.log_filters")

ned.menu.define {
  name = "git.log_menu",
  title = "Log",
  -- Match log::DEFAULT_ARGS for logs opened before the menu loads.
  value = { "--max-count=1024", "--follow" },
  switches = log_filters.switches,
  options = log_filters.options,
  groups = {
    { title = "Log",
      { "l", "current", command = "git.log_current" },
      { "o", "other", command = "git.log_other" },
      { "u", "related", command = "git.log_related" } },
    { title = "",
      { "L", "local branches", command = "git.log_branches" },
      { "b", "all branches", command = "git.log_all_branches" },
      { "a", "all references", command = "git.log_all" },
      { "B", "matching branches", command = "git.log_matching_branches", detail = 7 },
      { "T", "matching tags", command = "git.log_matching_tags", detail = 7 },
      { "m", "merged", command = "git.log_merged", detail = 7 } },
    { title = "Reflog",
      { "r", "current", command = "git.reflog_current" },
      { "O", "other", command = "git.reflog_other" },
      { "H", "HEAD", command = "git.reflog_head" } },
    { title = "Other",
      { "s", "shortlog", menu = "git.shortlog" } },
  },
}

ned.menu.define {
  name = "git.file_dispatch",
  title = "File",
  groups = {
    { title = "File actions",
      { "s", "Stage", command = "git.file_stage", when = "git_not_blob" },
      { "u", "Unstage", command = "git.file_unstage", when = "git_not_blob" },
      { ", x", "Untrack", command = "git.file_untrack" },
      { ", r", "Rename", command = "git.file_rename" },
      { ", k", "Delete", command = "git.file_delete", when = "git_not_blob" },
      { ", c", "Checkout", command = "git.file_checkout" },
      { ", R", "Restore", command = "git.file_restore" } },
    { title = "Inspect",
      { "D", "Diff...", menu = "git.diff" },
      { "d", "Diff", command = "git.diff_buffer_file" },
      { "L", "Log...", menu = "git.log_menu" },
      { "l", "Log", command = "git.log_buffer_file" },
      { "t", "Trace", command = "git.log_trace" },
      { "M", "Merged", command = "git.log_merged", detail = 7 },
      { "B", "Blame...", command = "git.blame_menu", stay = true },
      { "b", "Blame", command = "git.blame_toggle", inapt = "git_blob" },
      { "r", "Who removed each line", command = "git.blame_removal", when = "git_committed_blob" },
      { "f", "Last commit with each line", command = "git.blame_reverse", when = "git_committed_blob" },
      { "m", "Blame line", command = "blame.line_toggle", inapt = "git_blob" },
      { "q", "Quit blame", command = "git.blame_quit", when = "git_blaming" } },
    { title = "Navigate",
      { "p", "Prev blob", command = "git.blob_previous" },
      { "n", "Next blob", command = "git.blob_next", inapt = "git_not_blob" },
      { "v", "Goto blob", command = "git.find_file" },
      { "V", "Goto file", command = "git.blob_visit_file" },
      { "g", "Goto status", command = "git.status" },
      { "G", "Goto git buffer", command = "git.display_repository_buffer" } },
    { title = "More actions",
      { "c", "Commit", menu = "git.commit" },
      { "e", "Edit line's commit", command = "git.edit_line_commit", when = "git_not_blob" } },
  },
}

ned.menu.define {
  name = "git.blame_menu",
  title = "Blame",
  -- Match blame::DEFAULT_ARGS for automatic blame.
  value = { "-w" },
  switches = {
    { "-w", "-w", "Ignore whitespace" },
    { "-r", "--root", "Treat root commits as ordinary commits" },
    { "-P", "--first-parent", "Follow only first parent" },
    { "-M", "-M", "Detect lines moved or copied within a file" },
    { "-C", "-C", "Detect lines moved or copied between files" },
  },
  groups = {
    { title = "Actions",
      { "b", "Blame", command = "git.blame_toggle", inapt = "git_blob" },
      { "r", "Who removed each line", command = "git.blame_removal", when = "git_committed_blob" },
      { "f", "Last commit with each line", command = "git.blame_reverse", when = "git_committed_blob" },
      { "m", "Blame line", command = "blame.line_toggle", inapt = "git_blob" },
      { "w", "Copy commit hash", command = "blame.copy_hash", when = "git_blaming" },
      { "q", "Quit blame", command = "git.blame_quit", when = "git_blaming" } },
  },
}
