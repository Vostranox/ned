-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
t.lua [[
  ned.opt.prompt.layout = "list"
  ned.menus.edit("git.log_menu", {}, { detail = 7 })
]]
h.git("branch", "--set-upstream-to=feature/x", "main")
h.git("tag", "side", "feature/x")
h.git("tag", "feature/x", "HEAD~1")
h.git("update-ref", "refs/heads/-Bär", "refs/heads/feature/x")
h.status()
h.press "l u"
local function feature()
  return t.buffer("log: demo"):find("Add feature file", 1, true) ~= nil
end
t.ok(feature(), "Related uses the upstream branch even with a tag of the same name")

for _, branch in ipairs { "feature/x", "-Bär" } do
  h.press "Y"
  h.answer(branch)
  h.answer("main")
  local cherry = t.buffer("cherry: demo")
  local expected = h.git("cherry", "-v", "--abbrev", "main", "refs/heads/" .. branch)
  t.ok(cherry:find(expected, 1, true), cherry)
end

for _, case in ipairs { { "heads/feature/x", "B" }, { "side ", "T" }, { "side ", "T", "side" } } do
  h.status()
  h.press "y y M-4"
  local refs = t.buffer("refs: demo")
  local at = assert(refs:find(case[1], 1, true), refs)
  t.lua(("ned.view.current():set_selections({%d})"):format(utf8.len(refs:sub(1, at - 1))))
  h.press("l " .. case[2])
  h.answer(case[3] or "")
  t.eq(feature(), not case[3], "accepting uses the exact ref and typing uses Git's glob rules")
end
