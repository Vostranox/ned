-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local old, new = r.top .. "/old", r.top .. "/moved"
r.git("worktree", "add", "-qb", "recipes", old)
r.write("a.txt", "soup\n", old)
t.git.open(old)
t.open(old .. "/README")
r.run "git.diff_worktree"
r.eventually(function() return (t.buffer("diff: old") or ""):find("+soup", 1, true) end, "the original diff")
-- Advance the displayed model past the new handle's first generation.
for _, dish in ipairs { "bread", "rice", "stew" } do
  r.write("a.txt", dish .. "\n", old)
  t.keys "g"
  r.eventually(function() return (t.buffer("diff: old") or ""):find("+" .. dish, 1, true) end, dish)
end
r.idle()
r.move_worktree(old, new)
r.eventually(function() return t.lua("return ned.buffer.current().name") == "diff: moved" end, "the diff follows")
r.idle()
r.git("worktree", "add", "-qb", "lists", old)
r.write("a.txt", "shopping\n", old)
r.write("a.txt", "salad\n", new)
t.keys "g"
r.eventually(function() return (t.buffer("diff: moved") or ""):find("+salad", 1, true) end, "the moved diff refreshes")
local at = assert(t.buffer("diff: moved"):find("+salad", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
t.keys "RET"
r.eventually(function()
  local path = t.lua("return ned.buffer.current().path") or ""
  return path:gsub("\\", "/") == new .. "/a.txt"
end, "visit the moved file")
t.eq(t.buffer("a.txt"), "salad\n")
