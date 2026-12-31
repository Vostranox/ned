-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.merge"] = {
    title = "Merge",
    arguments_when = "not_merging",
    switches = {
      { "-f", "--ff-only", "Fast-forward only", exclusive = "ff" },
      { "-n", "--no-ff", "No fast-forward", exclusive = "ff" },
      { "-b", "-Xignore-space-change", "Ignore changes in amount of whitespace", detail = 5 },
      { "-w", "-Xignore-all-space", "Ignore whitespace when comparing lines", detail = 5 },
      { "+s", "--signoff", "Add Signed-off-by trailer", detail = 6 },
    },
    options = {
      { "-s", "--strategy=", "Strategy", choices = { "resolve", "recursive", "octopus", "ours", "subtree" } },
      { "-X", "--strategy-option=", "Strategy Option", detail = 5, choices = { "ours", "theirs", "patience" } },
      { "-A", "-Xdiff-algorithm=", "Diff algorithm", detail = 5, choices = { "default", "minimal", "patience", "histogram" } },
      { "-S", "--gpg-sign=", "Sign using gpg", detail = 5, source = "git-signing-keys" },
    },
    groups = {
      {
        title = "Actions",
        when = "merging",
        { "m", "Commit merge", command = "git.commit_create", inapt = "git.unmerged" },
        { "a", "Abort merge", command = "git.merge_abort" },
      },
      {
        title = "Actions",
        when = "not_merging",
        { "m", "Merge", command = "git.merge_plain" },
        { "e", "Merge and edit message", command = "git.merge_editmsg", inapt = "git.merge_ff_only" },
        { "n", "Merge but don't commit", command = "git.merge_nocommit", inapt = "git.merge_ff_only" },
        { "a", "Absorb", command = "git.merge_absorb", when = "other_branch" },
      },
      {
        when = "not_merging",
        { "p", "Preview incoming changes", command = "git.merge_preview" },
        { "s", "Squash merge", command = "git.merge_squash" },
        { "d", "Dissolve", command = "git.merge_dissolve", when = "other_branch" },
      },
    },
  },
}
