-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local git, press = h.git, h.press
local function current()
  return t.lua "return ned.buffer.current().name"
end

h.status()
local status = current()
for _, report in ipairs { { "Z l", "worktrees: demo" }, { "l s r", "*git-shortlog*" } } do
  press(report[1])
  if report[1] == "l s r" then h.answer "main" end
  t.eq(current(), report[2])
  press "q"
  t.eq(current(), status, "quit returns to status")
end

for _, filter in ipairs { { "- m", "Add helper" }, { "- n", "Add feature file" } } do
  press("y " .. filter[1] .. " y")
  h.eventually(function()
    return (t.buffer("refs: demo") or ""):find(filter[2], 1, true)
  end, "the HEAD filter lists the matching branch")
  press "q"
end

git("tag", "-d", "v1.0")
git("config", "core.editor", "false")
press "t r"
h.answer "v1.0"
h.answer "First release"
t.eq(git("tag", "-l", "--format=%(contents:subject)", "v1.0"), "First release")
press "q"
git("tag", "-d", "v1.0")
press "t - a r"
h.answer "v2.0"
t.ok(t.screen():find("Demo 2.0", 1, true), t.screen())
t.eq(git("tag", "--list", "v2.0"), "", "the first annotation is still editable")
h.answer " revised"
t.eq(git("tag", "-l", "--format=%(contents:subject)", "v2.0"), "Demo 2.0 revised")
press "q"
git("tag", "-d", "v2.0")
t.ok(t.api.start().edit)
press "t - a r"
t.type "v3.0"
t.keys "RET"
t.eq(t.api.wait_session(20000), "TAG_EDITMSG")
t.ok(t.buffer("TAG_EDITMSG"):find("Demo 3.0", 1, true))
press "C-c C-k"
t.eq(git("tag", "--list", "v3.0"), "", "cancelling the first annotation leaves no tag")
