-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.tag"] = {
    title = "Tag",
    switches = {
      { "-f", "--force", "Force" },
      { "-e", "--edit", "Edit message" },
      { "-a", "--annotate", "Annotate" },
      { "-s", "--sign", "Sign" },
    },
    options = {
      { "-u", "--local-user=", "Sign as", source = "git-signing-keys" },
    },
    groups = {
      {
        title = "Create",
        { "t", "tag", command = "git.tag_create" },
        { "r", "release", command = "git.tag_release" },
      },
      {
        title = "Do",
        { "k", "delete", command = "git.tag_delete", when = "git_has_tags" },
        { "p", "prune", command = "git.tag_prune", when = "git_has_remotes" },
      },
    },
  },
}
