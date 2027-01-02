-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-qc", "topic")
r.commit("Topic", { topic = "one\n" })
r.git("switch", "-q", "main")
r.commit("Mine", { mine = "two\n" })
local refs = r.git("show-ref")
r.open()
r.run "git.status_dwim"
r.idle()
local function dissolve()
  local index = r.git("write-tree")
  -- The external index writes can trigger a refresh while the menu is open.
  t.git.refresh(t.git.open(r.dir))
  r.idle()
  t.keys "m - f d"
  r.answer("Merge `main' into", "topic")
  r.shows "Do you really want to merge"
  t.keys "y"
  r.idle()
  t.eq(r.git("show-ref"), refs)
  t.eq(r.git("branch", "--show-current"), "main")
  t.eq(r.git("write-tree"), index)
end
dissolve()
t.eq(r.git("status", "--porcelain"), "")
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
dissolve()
t.eq(r.read("a.txt"), "staged\n")
