-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Status jumps, stash paths and global merge tool settings.

return {
  ["git.status_jump"] = {
    title = "Jump to",
    groups = {
      {
        title = "Jump to",
        { "z", "Stashes", command = "git.jump_to_stashes", inapt = "status_lacks_stashes" },
        { "t", "Tracked files", command = "git.jump_to_tracked", when = "status_file_lists" },
        { "n", "Untracked files", command = "git.jump_to_untracked", inapt = "status_lacks_untracked" },
        { "i", "Ignored files", command = "git.jump_to_ignored", when = "status_file_lists" },
        { "u", "Unstaged changes", command = "git.jump_to_unstaged", inapt = "status_lacks_unstaged" },
        { "s", "Staged changes", command = "git.jump_to_staged", inapt = "status_lacks_staged" },
      },
      {
        {
          "f u",
          "Unpulled from @{upstream}",
          command = "git.jump_to_unpulled_from_upstream",
          inapt = "status_lacks_unpulled_from_upstream",
        },
        {
          "f p",
          "Unpulled from <push-remote>",
          command = "git.jump_to_unpulled_from_pushremote",
          inapt = "status_lacks_unpulled_from_pushremote",
        },
        {
          "p u",
          "Unpushed to @{upstream}",
          command = "git.jump_to_unpushed_to_upstream",
          inapt = "status_lacks_unpushed_to_upstream",
        },
        {
          "p p",
          "Unpushed to <push-remote>",
          command = "git.jump_to_unpushed_to_pushremote",
          inapt = "status_lacks_unpushed_to_pushremote",
        },
        {
          "a",
          "Assume-unchanged files",
          command = "git.jump_to_assume_unchanged",
          when = "status_file_lists",
        },
        { "w", "Skip-worktree files", command = "git.jump_to_skip_worktree", when = "status_file_lists" },
      },
      {
        title = "Jump using",
        { "j", "Imenu", command = "git.jump_to_section" },
      },
    },
  },

  ["git.stash_push"] = {
    title = "Stash push",
    switches = {
      { "-u", "--include-untracked", "Also save untracked files", exclusive = "untracked" },
      { "-a", "--all", "Also save untracked and ignored files", exclusive = "untracked" },
      { "-k", "--keep-index", "Keep index", exclusive = "index" },
      { "-K", "--no-keep-index", "Don't keep index", exclusive = "index" },
    },
    options = {
      { "--", "--", "Limit to files", files = true, source = "git-files" },
    },
    groups = {
      {
        title = "Actions",
        { "P", "push", command = "git.stash_push" },
      },
    },
  },

  ["git.mergetool"] = {
    title = "Mergetool",
    options = {
      { "-t", "--tool=", "Override mergetool", source = "git-mergetools" },
    },
    groups = {
      {
        title = "Settings",
        { "=t", id = "global.merge.guitool", variable = { config = "merge.guitool", read = true, global = true } },
        { "=T", id = "global.merge.tool", variable = { config = "merge.tool", read = true, global = true } },
        {
          "-r",
          id = "mergetool.hideResolved", variable = { config = "mergetool.hideResolved", choices = { "true", "false" }, default = "false", global = true },
        },
        {
          "-b",
          id = "mergetool.keepBackup", variable = { config = "mergetool.keepBackup", choices = { "true", "false" }, default = "true", global = true },
        },
        {
          "-k",
          id = "mergetool.keepTemporaries", variable = {
            config = "mergetool.keepTemporaries",
            choices = { "true", "false" },
            default = "false",
            global = true,
          },
        },
        {
          "-w",
          id = "mergetool.writeToTemp", variable = { config = "mergetool.writeToTemp", choices = { "true", "false" }, default = "false", global = true },
        },
      },
      {
        title = "Actions",
        { "m", "Invoke mergetool", command = "git.mergetool" },
      },
    },
  },
}
