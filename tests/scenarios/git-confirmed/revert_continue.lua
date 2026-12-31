-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local first = r.commit("First", { first = "first\n" })
local clash = r.commit("Clash", { ["a.txt"] = "then\n" })
local head = r.commit("Later", { ["a.txt"] = "now\n" })
r.open()
for _, range in ipairs { clash, first .. "^.." .. clash } do
  r.write("b.txt", "other\n")
  r.git("add", "b.txt")
  r.run "git.revert_no_commit"
  r.answer("Revert changes", range)
  r.idle()
  t.eq(r.git("rev-parse", "REVERT_HEAD"), clash)
  r.write("a.txt", "resolved\n")
  r.git("add", "a.txt")
  r.run "git.sequencer_continue"
  r.idle()
  t.eq(r.git("rev-parse", "HEAD"), head)
  t.eq(r.git("show", ":b.txt"), "other")
  t.eq(r.git("show", ":a.txt"), "resolved")
  t.eq(r.read("first") ~= nil, range == clash)
  t.ok(not r.has("REVERT_HEAD"))
  t.eq(r.read(".git/sequencer/todo"), nil)
  r.git("restore", "--staged", "--worktree", ".")
end
