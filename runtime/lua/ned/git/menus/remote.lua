-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Fetch, pull, push and remote settings.

local function remote_variables(title, when)
  return {
    title = title,
    when = when,
    { "u", id = "remote.url", variable = { config = "remote.{remote}.url", read = true, multi = true } },
    { "U", id = "remote.fetch", variable = { config = "remote.{remote}.fetch", read = true, multi = true } },
    { "s", id = "remote.pushurl", variable = { config = "remote.{remote}.pushurl", read = true, multi = true } },
    { "S", id = "remote.push", variable = { config = "remote.{remote}.push", read = true, multi = true } },
    { "O", id = "remote.tagOpt", variable = { config = "remote.{remote}.tagOpt", choices = { "--no-tags", "--tags" } } },
    {
      "h",
      when = "follow_remote_head",
      id = "remote.followRemoteHEAD", variable = {
        config = "remote.{remote}.followRemoteHEAD",
        choices = { "create", "always", "warn" },
        default = "create",
      },
    },
  }
end

return {
  ["git.fetch"] = {
    title = "Fetch",
    switches = {
      { "-p", "--prune", "Prune deleted branches" },
      { "-t", "--tags", "Fetch all tags" },
      { "-u", "--unshallow", "Fetch full history", detail = 7 },
      { "-F", "--force", "Force" },
      { "-v", "--verbose", "Show fetch details" },
    },
    options = {
      { "-j", "--jobs=", "Number of parallel fetch jobs" },
    },
    groups = {
      {
        title = "Fetch from",
        when = "fetch_remotes",
        { "p", "{push_remote}", command = "git.fetch_push_remote", when = "branch" },
        { "u", "{remote}", command = "git.fetch_upstream", when = "fetch_remote" },
        { "e", "elsewhere", command = "git.fetch_elsewhere" },
        { "a", "all remotes", command = "git.fetch_all" },
      },
      {
        title = "Fetch",
        { "o", "another branch", command = "git.fetch_branch", when = "fetch_remotes" },
        { "r", "explicit refspec", command = "git.fetch_refspec", when = "fetch_remotes" },
        { "m", "submodules", command = "git.fetch_modules", when = "populated" },
      },
      {
        title = "Configure",
        { "C", "variables...", command = "git.branch_configure" },
      },
    },
  },

  ["git.pull"] = {
    title = "Pull",
    switches = {
      { "-f", "--ff-only", "Fast-forward only" },
      { "-A", "--autostash", "Autostash", detail = 7 },
      { "-F", "--force", "Force" },
    },
    options = {
      { "-r", "--rebase=", "Rebase local commits", choices = { "true", "merges", "false" } },
    },
    groups = {
      {
        title = "Pull into {branch} from",
        when = "branch",
        { "p", "{pull_target}", command = "git.pull_push_remote", when = "fetch_remotes" },
        { "u", "{upstream_pull}", command = "git.pull_upstream", when = "pull_upstream" },
        { "e", "elsewhere", command = "git.pull_elsewhere", when = "fetch_remotes" },
      },
      {
        title = "Pull into {local_upstream} from",
        when = "upstreams",
        { "U", "{upstream_upstream}", command = "git.pull_into_upstream", detail = 7 },
      },
      {
        title = "Configure",
        {
          "r",
          when = "branch",
          id = "branch.rebase", variable = {
            config = "branch.{branch}.rebase",
            choices = { "true", "merges", "interactive", "false" },
            fallback = "pull.rebase",
            default = "false",
          },
        },
        { "C", "variables...", command = "git.branch_configure" },
      },
    },
  },

  ["git.push"] = {
    title = "Push",
    switches = {
      { "-f", "--force-with-lease", "Force with lease" },
      { "-F", "--force", "Force without lease" },
      { "-a", "--atomic", "Update all selected refs or none" },
      { "-h", "--no-verify", "Skip local pre-push hook" },
      { "-n", "--dry-run", "Dry run" },
      { "-u", "--set-upstream", "Set upstream for pushed branches", detail = 5 },
      { "-T", "--tags", "Include all tags" },
      { "-t", "--follow-tags", "Include related annotated tags" },
    },
    options = {
      { "-o", "--push-option=", "Push option", source = "git-push-option", multi = true, detail = 5 },
    },
    groups = {
      {
        title = "Push {branch} to",
        when = "branch",
        { "p", "{push_target}", command = "git.push_push_remote", when = "push_remotes" },
        { "u", "{upstream_push}", command = "git.push_upstream", when = "upstream" },
        { "e", "elsewhere", command = "git.push_elsewhere", when = "push_remotes" },
      },
      {
        title = "Push",
        when = "push_remotes",
        { "o", "another branch", command = "git.push_other" },
        { "r", "explicit refspecs", command = "git.push_refspecs" },
        { "m", "matching branches", command = "git.push_matching" },
      },
      {
        when = "push_remotes",
        { "T", "a tag", command = "git.push_tag", when = "tag_refs" },
        { "t", "all tags", command = "git.push_tags" },
        { "n", "a note ref", command = "git.push_notes", detail = 6, when = "notes_refs" },
      },
      {
        title = "Configure",
        { "C", "variables...", command = "git.branch_configure" },
      },
    },
  },

  ["git.remote"] = {
    title = "Remote",
    value = { "--fetch" },
    switches = {
      { "-f", "--fetch", "Fetch after add", stored_as = "-f" },
    },
    groups = {
      remote_variables("Variables", "remote"),
      {
        title = "Actions",
        { "a", "Add", command = "git.remote_add" },
        { "r", "Rename", command = "git.remote_rename", when = "remotes" },
        { "k", "Remove", command = "git.remote_remove", when = "remotes" },
        { "C", "Configure...", command = "git.remote_configure", when = "remote" },
        { "p", "Prune stale branches", command = "git.remote_prune", when = "fetch_remotes" },
        { "P", "Prune stale refspecs", command = "git.remote_prune_refspecs", when = "fetch_remotes" },
        { "z", "Unshallow remote", command = "git.remote_unshallow", when = "shallow", detail = 7 },
        { "d u", "Update default branch", command = "git.update_default_branch", when = "primary_remote" },
      },
    },
  },

  ["git.remote_configure"] = {
    title = "Configure remote",
    groups = {
      remote_variables("Configure {remote}", "remote"),
    },
  },
}
