-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.gitignore"] = {
    title = "Gitignore",
    groups = {
      {
        title = "Gitignore",
        { "t", "shared at toplevel (.gitignore)", command = "git.gitignore_topdir" },
        { "s", "shared in subdirectory (path/to/.gitignore)", command = "git.gitignore_subdir" },
        { "p", "privately (.git/info/exclude)", command = "git.gitignore_gitdir" },
        { "g", "privately for all repositories (core.excludesFile)", command = "git.gitignore_global" },
      },
      {
        title = "Skip worktree",
        { "w", "do skip worktree", command = "git.skip_worktree", detail = 7 },
        { "W", "do not skip worktree", command = "git.no_skip_worktree", detail = 7 },
      },
      {
        title = "Assume unchanged",
        { "u", "do assume unchanged", command = "git.assume_unchanged", detail = 7 },
        { "U", "do not assume unchanged", command = "git.no_assume_unchanged", detail = 7 },
      },
    },
  },
}
