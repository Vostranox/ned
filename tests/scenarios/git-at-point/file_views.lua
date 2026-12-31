-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.resize(145, 47)
local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000))
  t.settle()
end

local function first_frame(key, mode)
  t.record_screens()
  press(key)
  for _, frame in ipairs(t.screens()) do
    local rows, line = frame:match("^(.*\n)([^\n]*)\n[^\n]*\n$")
    if line and line:find(mode, 1, true) then
      t.ok(rows:find("%S"), frame)
      return
    end
  end
  error(t.screen())
end

for _, key in ipairs { "l", "t" } do
  press "SPC m f"
  first_frame(key, " Log ")
  press "h"
  t.ok(t.screen():find("Log (change)", 1, true), t.screen())
  press "C-g"
  press "q"
end
first_frame("SPC m e", "staging: linear")
press "h"
for _, label in ipairs { "Diff (change)", "Log (change)" } do
  t.ok(t.screen():find(label, 1, true), t.screen())
end
press "C-g"

t.open(g.dir .. "/README.md")
press "SPC m f"
press "p"
press "SPC m f"
t.ok(t.screen():find("Who removed each line", 1, true), t.screen())
for _, label in ipairs { "Stage", "Unstage", "Delete", "Edit line's commit" } do
  t.ok(not t.screen():find(label, 1, true), t.screen())
end
