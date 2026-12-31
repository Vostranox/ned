-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.stash"] = {
    title = "Stash",
    switches = {
      { "-u", "--include-untracked", "With worktree, also save untracked files", exclusive = "untracked" },
      { "-a", "--all", "With worktree, also save untracked and ignored files", exclusive = "untracked" },
    },
    groups = {
      {
        title = "Stash",
        { "z", "both", command = "git.stash_both" },
        { "i", "index only", command = "git.stash_index" },
        { "w", "worktree", command = "git.stash_worktree" },
        { "x", "keeping index", command = "git.stash_keep_index" },
        { "P", "push", menu = "git.stash_push", detail = 5 },
      },
      {
        title = "Snapshot",
        { "Z", "both", command = "git.snapshot_both" },
        { "I", "index only", command = "git.snapshot_index" },
        { "W", "worktree", command = "git.snapshot_worktree" },
        { "r", "to wip ref", command = "git.wip_commit" },
      },
      {
        title = "Use", when = "stashes",
        { "a", "Apply", command = "git.stash_apply" },
        { "p", "Pop", command = "git.stash_pop" },
        { "k", "Drop", command = "git.stash_drop" },
      },
      {
        title = "Inspect",
        { "l", "List", command = "git.stash_list" },
        { "v", "Show", command = "git.stash_show", when = "stashes" },
      },
      {
        title = "Transform", when = "stashes",
        { "b", "Branch", command = "git.stash_branch" },
        { "B", "Branch here", command = "git.stash_branch_here" },
        { "f", "Format patch", command = "git.stash_format_patch" },
      },
    },
  },
}
