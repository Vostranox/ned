-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Shortlog, sparse checkout, history cleanup and the directory's Git menu.

return {
  ["git.shortlog"] = {
    title = "Shortlog",
    value = { "--numbered", "--summary" },
    switches = {
      { "-n", "--numbered", "Sort by number of commits" },
      { "-s", "--summary", "Show commit count summary only" },
      { "-e", "--email", "Show email addresses" },
    },
    options = {
      { "-g", "--group=", "Group commits by", choices = { "author", "committer", "trailer:" } },
      { "-f", "--format=", "Format string", detail = 7 },
      { "-w", "-w", "Linewrap", attached = true, detail = 7 },
    },
    groups = {
      {
        title = "Shortlog",
        { "s", "since", command = "git.shortlog_since" },
        { "r", "range", command = "git.shortlog_range" },
      },
    },
  },

  ["git.sparse_checkout"] = {
    title = "Sparse checkout",
    arguments_when = "not_sparse_checkout",
    switches = {
      { "-i", "--sparse-index", "Use sparse index" },
    },
    groups = {
      {
        title = "Actions",
        when = "not_sparse_checkout",
        { "e", "Enable sparse checkout", command = "git.sparse_checkout_enable" },
      },
      {
        title = "Actions",
        when = "sparse_checkout",
        { "d", "Disable sparse checkout", command = "git.sparse_checkout_disable" },
        { "r", "Reapply rules", command = "git.sparse_checkout_reapply" },
      },
      {
        when = "sparse_directories",
        { "s", "Set directories", command = "git.sparse_checkout_set" },
        { "a", "Add directories", command = "git.sparse_checkout_add" },
      },
    },
  },

  ["git.commit_absorb_menu"] = {
    title = "Absorb",
    value = { "-v" },
    switches = {
      { "-f", "--force", "Skip safety checks" },
      { "-v", "-v", "Increase verbosity" },
    },
    groups = {
      {
        title = "Actions",
        { "x", "Absorb", command = "git.commit_absorb" },
      },
    },
  },

  ["git.commit_autofixup_menu"] = {
    title = "Autofixup",
    value = { "-vv" },
    switches = {
      { "-v", "-vv", "Increase verbosity" },
    },
    options = {
      { "-c", "--context=", "Diff context lines" },
      { "-s", "--strict=", "Strictness" },
    },
    groups = {
      {
        title = "Actions",
        { "x", "Absorb", command = "git.commit_autofixup" },
      },
    },
  },

  ["dir.git"] = {
    title = "Git",
    groups = {
      {
        title = "Git",
        { "n", "Stage marked files", command = "dir.git_next_action" },
        { "c", "Create repository", command = "dir.git_create_repo" },
      },
    },
  },
}
