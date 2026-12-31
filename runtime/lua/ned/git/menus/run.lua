-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.run"] = {
    title = "Run",
    groups = {
      {
        title = "Run git subcommand",
        { "!", "in repository root", command = "git.run_git" },
        { "p", "in working directory", command = "git.run_git_here" },
      },
      {
        title = "Run shell command",
        { "s", "in repository root", command = "git.run_shell" },
        { "S", "in working directory", command = "shell.async_here" },
      },
      {
        title = "Launch",
        { "k", "gitk", command = "git.run_gitk" },
        { "a", "gitk --all", command = "git.run_gitk_all" },
        { "b", "gitk --branches", command = "git.run_gitk_branches" },
        { "g", "git gui", command = "git.run_git_gui" },
        { "m", "git mergetool --gui", command = "git.mergetool" },
      },
    },
  },
}
