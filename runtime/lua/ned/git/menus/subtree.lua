-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.subtree"] = {
    title = "Subtree",
    groups = {
      {
        title = "Subtree actions",
        { "i", "Import", menu = "git.subtree_import" },
        { "e", "Export", menu = "git.subtree_export" },
      },
    },
  },

  ["git.subtree_import"] = {
    title = "Subtree import",
    switches = {
      { "-s", "--squash", "Squash" },
    },
    options = {
      { "-P", "--prefix=", "Prefix", source = "git-prefixes" },
      { "-m", "--message=", "Message" },
    },
    groups = {
      {
        title = "Subtree import actions",
        { "a", "Add", command = "git.subtree_add" },
        { "c", "Add commit", command = "git.subtree_add_commit" },
      },
      {
        { "m", "Merge", command = "git.subtree_merge" },
        { "f", "Pull", command = "git.subtree_pull" },
      },
    },
  },

  ["git.subtree_export"] = {
    title = "Subtree export",
    switches = {
      { "-i", "--ignore-joins", "Ignore joins" },
      { "-j", "--rejoin", "Rejoin" },
    },
    options = {
      { "-P", "--prefix=", "Prefix", source = "git-prefixes" },
      { "-a", "--annotate=", "Annotate" },
      { "-b", "--branch=", "Branch" },
      { "-o", "--onto=", "Onto", source = "git-recent-revisions" },
    },
    groups = {
      {
        title = "Subtree export actions",
        { "p", "Push", command = "git.subtree_push" },
        { "s", "Split", command = "git.subtree_split" },
      },
    },
  },
}
