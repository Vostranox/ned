-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- `sequencing` covers both cherry-pick and revert.

local strategy = { "resolve", "recursive", "octopus", "ours", "subtree" }

return {
  ["git.cherry_pick"] = {
    title = "Cherry-pick",
    value = { "--ff" },
    arguments_when = "not_sequencing",
    switches = {
      { "-F", "--ff", "Attempt fast-forward" },
      { "-x", "-x", "Reference cherry in commit message" },
      { "-e", "--edit", "Edit commit messages" },
      { "+s", "--signoff", "Add Signed-off-by trailer", detail = 6 },
    },
    options = {
      { "-m", "--mainline=", "Replay merge relative to parent" },
      { "=s", "--strategy=", "Strategy", choices = strategy },
      { "-S", "--gpg-sign=", "Sign using gpg", detail = 5, source = "git-signing-keys" },
    },
    groups = {
      {
        title = "Actions",
        when = "sequencing",
        { "A", "Continue", command = "git.sequencer_continue", inapt = "git.unmerged" },
        { "s", "Skip", command = "git.sequencer_skip" },
        { "a", "Abort", command = "git.sequencer_abort" },
      },
      {
        title = "Apply here",
        when = "not_sequencing",
        { "A", "Pick", command = "git.cherry_copy" },
        { "a", "Apply", command = "git.cherry_apply" },
        { "h", "Harvest", command = "git.cherry_harvest" },
        { "m", "Squash", command = "git.merge_squash" },
      },
      {
        title = "Apply elsewhere",
        when = "not_sequencing",
        { "d", "Donate", command = "git.cherry_donate" },
        { "n", "Spin-out", command = "git.cherry_spinout" },
        { "s", "Spin-off", command = "git.cherry_spinoff" },
      },
    },
  },

  ["git.revert"] = {
    title = "Revert",
    value = { "--edit" },
    arguments_when = "not_sequencing",
    switches = {
      { "-e", "--edit", "Edit commit message", exclusive = "edit" },
      { "-E", "--no-edit", "Don't edit commit message", exclusive = "edit" },
      { "+s", "--signoff", "Add Signed-off-by trailer", detail = 6 },
    },
    options = {
      { "-m", "--mainline=", "Replay merge relative to parent" },
      { "=s", "--strategy=", "Strategy", choices = strategy },
      { "-S", "--gpg-sign=", "Sign using gpg", detail = 5, source = "git-signing-keys" },
    },
    groups = {
      {
        title = "Actions",
        when = "sequencing",
        { "V", "Continue", command = "git.sequencer_continue", inapt = "git.unmerged" },
        { "s", "Skip", command = "git.sequencer_skip" },
        { "a", "Abort", command = "git.sequencer_abort" },
      },
      {
        title = "Actions",
        when = "not_sequencing",
        { "V", "Revert commit(s)", command = "git.revert_and_commit" },
        { "v", "Revert changes", command = "git.revert_no_commit" },
      },
    },
  },

  ["git.reset"] = {
    title = "Reset",
    groups = {
      {
        title = "Reset",
        { "b", "branch", command = "git.branch_reset" },
        { "f", "file", command = "git.file_checkout" },
      },
      {
        title = "Reset this",
        { "m", "mixed    (HEAD and index)", command = "git.reset_mixed" },
        { "s", "soft     (HEAD only)", command = "git.reset_soft" },
        { "h", "hard     (HEAD, index and worktree)", command = "git.reset_hard" },
        { "k", "keep     (HEAD and index, keeping uncommitted)", command = "git.reset_keep" },
        { "i", "index    (only)", command = "git.reset_index" },
        { "w", "worktree (only)", command = "git.reset_worktree" },
      },
    },
  },
}
