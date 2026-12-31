-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
-- The branch already has the worktree version of a.txt. Only the index patch fails.
r.write("a.txt", "index\n")
r.git("add", "a.txt")
r.write("a.txt", "branch\n")
r.write("b.txt", "work\n")
r.git("stash", "push", "-q")
local stash = r.git("rev-parse", "stash@{0}")
t.eq(r.git("show", stash .. "^2:a.txt"), "index")
t.eq(r.git("show", stash .. ":a.txt"), "branch")
r.commit("Main", { ["a.txt"] = "branch\n" })
r.git("config", "stash.index", "true")
r.open()
for _, command in ipairs { "git.stash_apply", "git.stash_pop" } do
  r.run(command)
  r.answer("stash (default stash@{0})", "")
  r.echoes "without its index"
  r.idle()
  t.eq(r.git("rev-parse", "stash@{0}"), stash)
  t.eq(r.git("diff", "--cached", "--name-only"), "")
  t.eq(r.read("a.txt"), "branch\n")
  t.eq(r.read("b.txt"), "work\n")
  r.git("restore", "b.txt")
end
