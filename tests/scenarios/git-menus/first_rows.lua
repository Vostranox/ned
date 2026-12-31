-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
t.resize(176, 40)
local function open(keys, name, ready)
  t.record_screens()
  t.record_cursor()
  h.press(keys)
  t.ok(t.buffer(name):find(ready, 1, true), t.screen())
  local cursors = t.cursor_lines()
  for i, screen in ipairs(t.screens()) do
    if screen:find(" " .. name .. " ", 1, true) and not screen:find(ready, 1, true) then
      t.ok(cursors[i]:find("%S"), "empty " .. name .. " in frame " .. i .. "\n" .. screen)
    end
  end
end
h.status()
h.press "y"
open("y", "refs: demo", "Refs compared")
local at = assert(t.buffer("refs: demo"):find("feature/x", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
open("RET", "revision: demo", "Parent")
h.press "q"
h.press "Q"
h.answer "rev-parse HEAD"
open("$", "process: demo", "rev-parse")
