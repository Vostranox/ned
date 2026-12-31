-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["git.clone"] = {
    title = "Clone",
    switches = {
      { "-B", "--single-branch", "Clone a single branch" },
      { "-n", "--no-tags", "Do not clone tags except in mirrors" },
      { "-S", "--recurse-submodules", "Clone submodules", detail = 6 },
      { "-l", "--no-local", "Disable local optimization", detail = 7 },
      { "-s", "--shared", "Share objects in local clones", detail = 7 },
      { "-h", "--no-hardlinks", "Do not use hardlinks" },
    },
    options = {
      { "-o", "--origin=", "Set name of remote" },
      { "-b", "--branch=", "Set HEAD branch" },
      { "-d", "--depth=", "Shallow clone depth" },
      { "-f", "--filter=", "Filter some objects", source = "git-clone-filter", detail = 7 },
      { "-g", "--separate-git-dir=", "Separate git directory", detail = 7, source = "directory" },
      { "-t", "--template=", "Use template directory", detail = 6, source = "existing-directory" },
    },
    groups = {
      {
        title = "Clone",
        { "C", "regular", command = "git.clone_regular" },
        { "s", "shallow", command = "git.clone_shallow" },
        { "d", "shallow since date", command = "git.clone_shallow_since", detail = 7 },
        { "e", "shallow excluding", command = "git.clone_shallow_exclude", detail = 7 },
        { ">", "sparse checkout", command = "git.clone_sparse", detail = 6 },
        { "b", "bare", command = "git.clone_bare" },
        { "m", "mirror", command = "git.clone_mirror" },
      },
    },
  },
}
