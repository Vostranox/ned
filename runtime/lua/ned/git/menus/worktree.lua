-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.worktree"] = {
    title = "Worktree",
    switches = {
      -- git.worktree_space overrides the saved switch each time the menu opens.
      { "-s", "--space", "In a space", option = "git.worktree_space" },
      { "-n", "--no-cone", "Sparse worktree without cone mode" },
    },
    groups = {
      {
        title = "Create new",
        { "b", "worktree", command = "git.worktree_checkout" },
        { "c", "branch and worktree", command = "git.worktree_branch" },
        { "s", "sparse worktree", command = "git.worktree_add_sparse" },
      },
      {
        title = "Commands",
        { "l", "List worktrees", command = "git.worktree_list" },
        { "L", "Lock worktree", command = "git.worktree_lock", when = "worktree_unlocked" },
        { "U", "Unlock worktree", command = "git.worktree_unlock", when = "worktree_locked" },
        { "r", "Repair worktree links", command = "git.worktree_repair", when = "worktree_linked" },
        { "p", "Prune stale entries", command = "git.worktree_prune" },
        { "m", "Move worktree", command = "git.worktree_move", when = "worktree_unlocked" },
        { "k", "Delete worktree", command = "git.worktree_delete", when = "worktree_unlocked" },
        { "g", "Visit worktree", command = "git.worktree_status", when = "worktree_visit" },
      },
    },
  },
}
