-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.submodule"] = {
    title = "Submodule",
    switches = {
      { "-f", "--force", "Force" },
      { "-r", "--recursive", "Recursive" },
      { "-N", "--no-fetch", "Do not fetch" },
      { "-U", "--remote", "Use upstream tip" },
      { "-a", "--all", "All modules" },
    },
    options = {
      { "-C", "Update method", id = "update-method", switches = { "--checkout", "--rebase", "--merge" } },
    },
    groups = {
      {
        title = "One module actions",
        { "a", "Add            git submodule add [--force]", command = "git.submodule_add" },
        { "r", "Register       git submodule init", command = "git.submodule_register", when = "modules" },
        { "p", "Populate       git submodule update --init [--recursive]", command = "git.submodule_populate", when = "unpopulated" },
        {
          "u",
          "Update         git submodule update [--force] [--no-fetch] [--remote] [--recursive] "
            .. "[--checkout|--rebase|--merge]",
          command = "git.submodule_update", when = "populated",
        },
        { "s", "Synchronize    git submodule sync [--recursive]", command = "git.submodule_synchronize", when = "registered" },
        { "d", "Unpopulate     git submodule deinit [--force]", command = "git.submodule_unpopulate", when = "populated" },
        { "k", "Remove", command = "git.submodule_remove", when = "modules" },
      },
      {
        title = "Populated modules actions",
        { "l", "List modules", command = "git.submodule_list" },
        { "f", "Fetch modules", command = "git.fetch_modules", when = "populated" },
        { "U", "Update all modules", command = "git.submodule_update_all", when = "modules" },
        { "!", "Run in each module", command = "git.submodule_foreach", when = "populated" },
      },
    },
  },
}
