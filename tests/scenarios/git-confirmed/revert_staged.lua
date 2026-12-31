-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local head = r.commit("Change a", { ["a.txt"] = "other\n" })
r.write("b.txt", "unrelated\n")
r.git("add", "b.txt")
r.open()
r.run "git.revert_no_commit"
r.answer("Revert changes", "HEAD")
r.idle()
t.eq(r.git("show", ":a.txt"), "a")
r.run "git.sequencer_continue"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("show", ":b.txt"), "unrelated")

-- A single revert started in a terminal can leave just REVERT_HEAD.
r.git("restore", "--staged", "--worktree", "a.txt")
r.git("revert", "-n", "HEAD")
t.eq(r.read(".git/sequencer/opts"), nil)
local index = r.git("write-tree")
r.run "git.sequencer_continue"
r.idle()
t.ok(not r.has("REVERT_HEAD"))
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("write-tree"), index)
t.eq(r.read("a.txt"), "a\n")
t.eq(r.read("b.txt"), "unrelated\n")

-- Work staged before a conflicted revert -n is already in its automatic tree.
r.git("restore", "--staged", "--worktree", ".")
local later = r.commit("Later", { ["a.txt"] = "later\n" })
r.write("b.txt", "already staged\n")
r.git("add", "b.txt")
t.eq(t.git.git(r.dir, "revert", "-n", head).code, 1)
r.write("a.txt", "resolved\n")
r.git("add", "a.txt")
if r.has("AUTO_MERGE") then
  r.run "git.sequencer_continue"
  r.idle()
  t.eq(r.git("rev-parse", "HEAD"), later)
  t.eq(r.git("show", ":a.txt"), "resolved")
  t.eq(r.git("show", ":b.txt"), "already staged")
  t.eq(r.read("b.txt"), "already staged\n")
  t.ok(not r.has("REVERT_HEAD"))
else
  r.git("revert", "--quit")
end
r.git("restore", "--staged", "--worktree", ".")

-- A resolved ordinary single revert has no options either. Take the staged fix.
t.eq(t.git.git(r.dir, "revert", "--no-edit", head).code, 1)
r.write("a.txt", "resolved\n")
r.write("b.txt", "build fix\n")
r.git("add", "-u")
r.run "git.sequencer_continue"
r.idle()
t.eq(r.git("rev-parse", "HEAD^"), later)
t.eq(r.git("show", "HEAD:a.txt"), "resolved")
t.eq(r.git("show", "HEAD:b.txt"), "build fix")
t.eq(r.git("status", "--porcelain"), "")
