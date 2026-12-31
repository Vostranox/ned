-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local press = h.press
local refs = "refs: demo"
h.git("branch", "--set-upstream-to=main", "feature/x")
h.status()
press "y"
press "y"
local pos = assert(t.buffer(refs):find("feature/x", 1, true)) - 1
t.lua(("ned.view.current():set_selections({%d})"):format(pos))
press "y"
press "o"
press "RET"
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "demo" then return true end
  end
  return false
]], t.screen())
local cursor = t.lua("return ned.view.current():selections()[1].head")
t.eq(t.buffer(refs):sub(cursor + 1):match("^%S+"), "feature/x")
press "Y"
press "RET"
press "RET"
local cherry = t.buffer("cherry: demo")
t.ok(cherry:find("Upstream: main", 1, true) and cherry:find("Cherry commits (1)", 1, true), cherry)
press "q"

for _, key in ipairs { "m", "n" } do
  press "y"
  press("- " .. key)
  press "y"
  local listing = t.buffer(refs)
  t.ok(listing:find("Branches (1)", 1, true), listing)
  t.eq(listing:find("  feature/x ", 1, true) ~= nil, key == "n", listing)
end
