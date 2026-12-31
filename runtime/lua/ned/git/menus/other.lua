-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Bisect, patches, compare, refs and log refresh menus.

local log_filters = require("ned.git.log_filters")

return {
  ["git.bisect"] = {
    title = "Bisect",
    arguments_when = "not_bisecting",
    switches = {
      { "-n", "--no-checkout", "Don't checkout commits" },
      { "-p", "--first-parent", "Follow only first parent of a merge" },
    },
    options = {
      { "=o", "--term-old=", "Old/good term", detail = 6 },
      { "=n", "--term-new=", "New/bad term", detail = 6 },
    },
    groups = {
      {
        title = "Actions",
        when = "not_bisecting",
        { "B", "Start", command = "git.bisect_start" },
        { "s", "Start script", id = "git.bisect_start_script", command = "git.bisect_run" },
      },
      {
        title = "Actions",
        when = "bisecting",
        { "B", "Bad", command = "git.bisect_bad" },
        { "g", "Good", command = "git.bisect_good" },
        { "m", "Mark", command = "git.bisect_mark", detail = 6 },
        { "k", "Skip", command = "git.bisect_skip" },
        { "r", "Reset", command = "git.bisect_reset" },
        { "s", "Run script", command = "git.bisect_run" },
      },
    },
  },

  ["git.patch"] = {
    title = "Patch",
    groups = {
      {
        title = "Actions",
        { "c", "Create patches", menu = "git.patch_create" },
        { "w", "Apply patches", menu = "git.am" },
      },
      {
        { "a", "Apply plain patch", menu = "git.patch_apply" },
        { "s", "Save diff as patch", command = "git.patch_save", when = "patch_source" },
      },
      {
        { "r", "Request pull", command = "git.request_pull", when = "remotes" },
      },
    },
  },

  ["git.am"] = {
    title = "Apply patches",
    value = { "--3way" },
    arguments_when = "not_am_in_progress",
    switches = {
      { "-3", "--3way", "Fall back on 3way merge" },
      { "-R", "--reject", "Reject only failed hunks" },
      { "-c", "--scissors", "Remove text before scissors line" },
      { "-k", "--keep", "Inhibit removal of email cruft", exclusive = "subject" },
      { "-b", "--keep-non-patch", "Limit removal of email cruft", exclusive = "subject" },
      { "-d", "--committer-date-is-author-date", "Use author date as committer date" },
      { "-t", "--ignore-date", "Use current time as author date" },
      { "+s", "--signoff", "Add Signed-off-by trailer", detail = 6 },
    },
    options = {
      { "-p", "-p", "Strip leading path components", attached = true },
      { "-S", "--gpg-sign=", "Sign using gpg", detail = 5, source = "git-signing-keys" },
    },
    groups = {
      {
        title = "Apply",
        when = "not_am_in_progress",
        { "m", "mbox or maildir", command = "git.am_apply_maildir" },
        { "w", "patches", command = "git.am_apply_patches" },
        { "a", "plain patch", menu = "git.patch_apply" },
      },
      {
        title = "Actions",
        when = "am_in_progress",
        { "w", "Continue", command = "git.am_continue" },
        { "s", "Skip", command = "git.am_skip" },
        { "a", "Abort", command = "git.am_abort" },
      },
    },
  },

  ["git.compare"] = {
    title = "Compare",
    groups = {
      {
        title = "Compare",
        { "E", "Compare at point", command = "git.compare_dwim" },
        { "s", "Stage", command = "git.compare_stage" },
        { "t", "Resolve using mergetool", id = "git.resolve_mergetool", command = "git.mergetool" },
        { "T", "Mergetool settings", menu = "git.mergetool" },
        { "u", "Show unstaged", command = "git.compare_unstaged" },
        { "i", "Show staged", command = "git.compare_staged" },
        { "w", "Show worktree", command = "git.compare_worktree" },
        { "c", "Show commit", command = "git.compare_commit" },
        { "r", "Show range", command = "git.compare_range" },
        { "z", "Show stash", command = "git.compare_stash" },
      },
    },
  },

  ["git.show_refs"] = {
    title = "Show refs",
    switches = {
      { "-m", "--merged", "Merged to HEAD" },
      { "-n", "--no-merged", "Not merged to HEAD" },
    },
    options = {
      { "-c", "--contains=", "Contains", source = "git-recent-revisions" },
      { "-M", "--merged=", "Merged", source = "git-recent-revisions" },
      { "-N", "--no-merged=", "Not merged", source = "git-recent-revisions" },
      { "-s", "--sort=", "Sort", source = "git-ref-sort" },
    },
    groups = {
      {
        title = "Actions",
        { "y", "Show refs, comparing them with HEAD", command = "git.show_refs_head" },
        { "c", "Show refs, comparing them with current branch", command = "git.show_refs_current" },
        { "o", "Show refs, comparing them with other branch", command = "git.show_refs_other" },
        { "r", "Show refs, changing commit count display", command = "git.refs_commit_count" },
      },
    },
  },

  ["git.log_refresh"] = {
    title = "Log refresh",
    switches = log_filters.switches,
    options = log_filters.options,
    groups = {
      {
        title = "Refresh",
        when = "log",
        { "g", "buffer", command = "git.log_refresh_buffer" },
        { "s", "buffer and set defaults", command = "git.log_set_defaults" },
        { "w", "buffer and save defaults", command = "git.log_save_defaults" },
      },
      {
        title = "Margin",
        when = "not_reflog",
        inapt = "git_no_log_margin",
        { "L", "Toggle visibility", command = "git.margin_toggle", stay = true },
        { "l", "Cycle style", command = "git.margin_cycle_style", stay = true },
        { "d", "Toggle details", command = "git.margin_toggle_details", stay = true },
        { "x", "Toggle shortstat", command = "git.margin_toggle_shortstat", stay = true, inapt = "git_no_shortstat" },
      },
      {
        title = "Toggle",
        { "b", "buffer lock", command = "git.toggle_buffer_lock", stay = true, inapt = "git_no_buffer_lock" },
      },
    },
  },
}
