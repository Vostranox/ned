-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("a.txt", "first change\n")
r.git("stash", "push", "-m", "first")
r.write("b.txt", "second change\n")
r.git("stash", "push", "-m", "second")
r.open()
r.run "git.stash_list"
r.idle()

local function row(n)
  local offset = assert(t.buffer("stashes: repo"):find("stash@{" .. n .. "}", 1, true)) - 1
  t.lua(("ned.view.current():set_selections({%d})"):format(offset))
  return offset
end

local first = row(1)
t.keys "RET"
r.idle()
t.ok(t.buffer("stash: repo"):find("+first change", 1, true))
r.run "jump.back"
r.idle()
t.eq(t.lua("return ned.buffer.current().name"), "stashes: repo")
t.eq(t.lua("return ned.view.current():selections()[1].head"), first)
row(0)
t.record_screens()
t.keys "RET"
r.idle()
for _, frame in ipairs(t.screens()) do
  t.ok(not (frame:find("^stash@{1}") and frame:find("+first change", 1, true)), frame)
end
t.ok(t.buffer("stash: repo"):find("+second change", 1, true))
