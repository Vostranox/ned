-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local function branch_variables()
  return {
    { "d", id = "branch.description", variable = { config = "branch.{branch}.description", read = true } },
    { "u", id = "branch.merge", variable = { config = "branch.{branch}.merge", upstream = true } },
    {
      "r",
      id = "branch.rebase", variable = {
        config = "branch.{branch}.rebase",
        choices = { "true", "merges", "interactive", "false" },
        fallback = "pull.rebase",
        default = "false",
      },
    },
    { "p", id = "branch.pushRemote", when = "remotes", variable = { config = "branch.{branch}.pushRemote", remotes = true, fallback = "remote.pushDefault" } },
  }
end

local function default_variables()
  return {
    {
      "R",
      id = "pull.rebase", variable = { config = "pull.rebase", choices = { "true", "merges", "interactive", "false" }, default = "false" },
    },
    { "P", id = "remote.pushDefault", when = "remotes", variable = { config = "remote.pushDefault", remotes = true } },
    { "B", "Update default branch", command = "git.update_default_branch", when = "primary_remote" },
  }
end

local function group(title, when, items)
  local g = { title = title, when = when }
  for _, item in ipairs(items) do
    g[#g + 1] = item
  end
  return g
end

return {
  ["git.branch"] = {
    title = "Branch",
    switches = {
      { "-m", "--merge", "Automatically merge conflicting local modifications", detail = 6 },
      { "-r", "--recurse-submodules", "Recurse submodules on checkout or branch creation", detail = 7 },
      { "-s", "--space", "New worktree in a space", detail = 5, option = "git.worktree_space" },
    },
    groups = {
      group("Configure {branch}", "branch", branch_variables()),
      group("Configure repository defaults", nil, default_variables()),
      {
        title = "Checkout",
        { "b", "branch/revision", command = "git.checkout" },
        { "l", "local branch", command = "git.branch_checkout" },
        { "o", "new orphan", command = "git.branch_orphan", detail = 6 },
        { "f", "remote ref", command = "git.checkout_remote_ref", detail = 6, when = "remotes" },
      },
      {
        { "c", "new branch", command = "git.branch_and_checkout" },
        { "s", "new spin-off", command = "git.branch_spinoff", when = "branch" },
        { "w", "new worktree", command = "git.worktree_checkout", detail = 5 },
      },
      {
        title = "Create",
        { "n", "new branch", command = "git.branch_create" },
        { "S", "new spin-out", command = "git.branch_spinout", when = "branch" },
        { "W", "new worktree", command = "git.worktree_branch", detail = 5 },
      },
      {
        title = "Do",
        { "C", "configure...", command = "git.branch_configure" },
        { "m", "rename", command = "git.branch_rename", when = "local_branches" },
        { "x", "reset", command = "git.branch_reset", when = "local_branches" },
        { "k", "delete", command = "git.branch_delete", when = "branches" },
        { "h", "shelve", command = "git.branch_shelve", detail = 7, when = "other_branch" },
        { "H", "unshelve", command = "git.branch_unshelve", detail = 7, when = "shelved" },
      },
    },
  },

  ["git.branch_configure"] = {
    title = "Configure branch",
    groups = {
      group("Configure {branch}", "branch", branch_variables()),
      group("Configure repository defaults", nil, default_variables()),
      {
        title = "Configure branch creation",
        {
          "a m",
          id = "branch.autoSetupMerge", variable = {
            config = "branch.autoSetupMerge",
            choices = { "always", "true", "false", "inherit", "simple" },
            default = "true",
          },
        },
        {
          "a r",
          id = "branch.autoSetupRebase", variable = {
            config = "branch.autoSetupRebase",
            choices = { "always", "local", "remote", "never" },
            default = "never",
          },
        },
      },
    },
  },
}
