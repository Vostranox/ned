-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-menus/support/driver.lua")
local function current()
  return t.lua "return ned.buffer.current().name"
end

local function check_lock(key, open, other, needle)
  h.press(key)
  local locked = current()
  local first = t.buffer(locked)
  t.ok(not first:find(needle, 1, true), first)
  open()
  t.ok(t.buffer(current()):find(needle, 1, true), t.buffer(current()))
  h.press(key)
  t.eq(current(), locked)
  t.eq(t.buffer(locked), first, "locking the same history keeps its filters")

  other()
  local unlocked = current()
  local second = t.buffer(unlocked)
  t.ok(second:find(needle, 1, true), second)
  t.lua(("ned.view.current():set_buffer(ned.buffer.get(%q))"):format(locked))
  h.press(key)
  t.eq(current(), unlocked)
  t.eq(t.buffer(unlocked), second, "unlocking keeps the other buffer's filters")
end

t.lua [[ ned.opt.git.side_by_side = "never" ]]
h.status()
h.press "l -n -n 1 RET l"
check_lock("L b", function() h.press "l l" end, function() h.press "l a" end, "Initial commit")

h.press "d -U 0 RET r"
h.answer("HEAD~1..HEAD")
check_lock("D b", function()
  h.press "d r"
  h.answer("HEAD~1..HEAD")
end, function()
  h.press "d r"
  h.answer("HEAD~2..HEAD")
end, 'println!("hi");')
