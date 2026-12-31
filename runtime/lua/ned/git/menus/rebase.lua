-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.rebase"] = {
    title = "Rebase",
    value = { "--autostash" },
    arguments_when = "not_in_progress",
    switches = {
      { "-k", "--keep-empty", "Keep empty commits" },
      { "-u", "--update-refs", "Update branches" },
      { "-f", "--force-rebase", "Force rebase", detail = 7 },
      { "-d", "--committer-date-is-author-date", "Use author date as committer date" },
      { "-t", "--ignore-date", "Use current time as author date" },
      { "-a", "--autosquash", "Autosquash" },
      { "-A", "--autostash", "Autostash" },
      { "-i", "--interactive", "Interactive" },
      { "-h", "--no-verify", "Disable hooks" },
      { "+s", "--signoff", "Add Signed-off-by trailer", detail = 6 },
    },
    options = {
      { "-r", "--rebase-merges=", "Rebase merges", choices = { "no-rebase-cousins", "rebase-cousins" } },
      { "-s", "--strategy=", "Strategy", detail = 7, choices = { "resolve", "recursive", "octopus", "ours", "subtree" } },
      { "-X", "--strategy-option=", "Strategy Option", detail = 7, choices = { "ours", "theirs", "patience" } },
      { "=X", "-Xdiff-algorithm=", "Diff algorithm", detail = 7, choices = { "default", "minimal", "patience", "histogram" } },
      { "-x", "--exec=", "Run command after commits", detail = 7, source = "shell-command" },
      { "-S", "--gpg-sign=", "Sign using gpg", detail = 5, source = "git-signing-keys" },
    },
    groups = {
      {
        title = "Actions",
        when = "rebasing",
        { "r", "Continue", command = "git.rebase_continue", inapt = "git.unmerged" },
        { "s", "Skip", command = "git.rebase_skip" },
        { "e", "Edit", command = "git.rebase_edit", when = "interactive_rebase" },
        { "a", "Abort", command = "git.rebase_abort" },
      },
      {
        title = "Rebase {branch} onto",
        when = "not_in_progress",
        { "p", "{pull_target}", command = "git.rebase_onto_pushremote", when = "push_branch" },
        { "u", "{upstream_pull}", command = "git.rebase_onto_upstream", when = "branch" },
        { "e", "elsewhere", command = "git.rebase_branch" },
      },
      {
        title = "Rebase",
        when = "not_in_progress",
        { "i", "interactively", command = "git.rebase_interactive" },
        { "s", "a subset", command = "git.rebase_subset" },
      },
      {
        when = "not_in_progress",
        { "m", "to modify a commit", command = "git.rebase_edit_commit" },
        { "w", "to reword a commit", command = "git.rebase_reword_commit" },
        { "k", "to remove a commit", command = "git.rebase_remove_commit" },
      },
      {
        when = "not_in_progress",
        { "f", "to autosquash", command = "git.rebase_autosquash" },
        { "t", "to change dates", command = "git.reshelve_since", when = "branch", detail = 6 },
      },
    },
  },
}
