-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A restored buffer move stays in the full history and the lookup key skips it.
-- With `session.jump_history` off, a restored window starts with no history.
-- ext: proc

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local lines = {}
for i = 1, 40 do
  lines[#lines + 1] = ("line %d"):format(i)
end
local a = t.file("work/a.txt", table.concat(lines, "\n") .. "\n")

local function point()
  return t.lua "return ned.window.current():selections()[1].head"
end

local function jumps_recorded()
  return t.lua [[
    local s = ned.session.capture()
    local tab = s.frames[1].tabs[1]
    return tab.jumps and #tab.jumps or 0
  ]]
end

local function jump_and_save()
  t.open(a)
  t.keys "M-x move.buffer_start RET"
  t.keys "M-x move.buffer_end RET"
  t.ok(point() > 0, "at the end")
  t.keys "M-x session.save RET"
  t.expect_echo "Session saved"
end

local function restore()
  t.keys "C-x 1 C-x 2 C-x o C-x 1"
  t.lua [[ ned.spawn(function() ned.buffer.get("a.txt"):kill() end) ]]
  t.settle()
  t.keys "M-x session.restore RET"
  wait_for(function() return t.buffer("a.txt") == table.concat(lines, "\n") .. "\n" end, "the restored file")
  t.lua [[ for _, w in ipairs(ned.window.list()) do if w.buffer.name == "a.txt" then w:select() end end ]]
end

t.eq(t.lua "return ned.opt.session.jump_history", true, "on by default")
t.keys "M-x"
t.type "settings.menu"
t.keys "RET"
t.keys "o"
t.keys "S"
t.ok(t.buffer("menu"):find("jump history on", 1, true), "the settings row:\n" .. t.buffer("menu"))
t.keys "C-g C-g C-g"
jump_and_save()
t.ok(jumps_recorded() >= 1, "on: the session records the window's jump history")
restore()
t.ok(point() > 0, "the window is at the end again")
t.keys "M-,"
t.expect_echo "No earlier jump"
t.keys "M-x jump.back RET"
t.eq(point(), 0, "jump.back returns to the start, across the restore")

t.lua [[ ned.opt.session.jump_history = false ]]
jump_and_save()
t.eq(jumps_recorded(), 0, "off: no jump history in the session")
restore()
local before = point()
t.keys "M-x jump.back RET"
t.eq(point(), before, "off: a restored window has no place to go back to")
