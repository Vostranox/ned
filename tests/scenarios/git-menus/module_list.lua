-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("super")
local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000))
  t.settle()
end
local function current()
  return t.lua "return ned.buffer.current().name"
end

t.open(g.dir .. "/README")
press "C-x g"
press "o"
t.record_screens()
press "l"
local list = "modules: super"
t.eq(current(), list)
for _, frame in ipairs(t.screens()) do
  if frame:find(list, 1, true) then
    t.ok(frame:find("Path", 1, true) and frame:find("sub", 1, true), frame)
  end
end
press "<backspace>"
t.eq(current(), list)
t.ok(t.lua [[
  for _, window in ipairs(ned.window.list()) do
    if window.buffer.name == "sub" then return true end
  end
  return false
]], t.screen())
press "RET"
t.eq(current(), "sub")
t.ok(t.screen():find("B<U", 1, true), t.screen())
