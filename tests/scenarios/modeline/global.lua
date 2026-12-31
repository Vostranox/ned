-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- One mode line follows the selected window across the frame.

local t = ned.test
t.area_keys()
t.file("a.txt", "alpha\n")
t.file("b.txt", "beta\n")
t.open "a.txt"
t.keys "C-x 2"
t.open "b.txt"

local function lines()
  local out = {}
  for line in t.screen():gmatch("([^\n]*)\n") do
    out[#out + 1] = line
  end
  return out
end
local function count(name)
  return select(2, t.screen():gsub(name:gsub("%.", "%%."), ""))
end
local function shown()
  return t.lua "return ned.buffer.current().name"
end

local screen = lines()
t.lua [[ ned.opt.modeline.padding = 0 ]]
t.settle()
t.eq(#lines(), #screen, "the gap alone takes the row the room needs: 24 rows of 20 pixels leave none spare")
t.lua [[ ned.opt.modeline.gap = 0 ]]
t.settle()
t.eq(#lines(), #screen + 1, "without padding or gap, the windows keep every row")
t.lua [[
  ned.opt.modeline.padding = 0.1
  ned.opt.modeline.gap = 0.2
]]
t.settle()
t.eq(#lines(), #screen)
t.eq(count "b.txt" .. " " .. count "a.txt", "1 0", "one mode line, the selected window's")
local bar = screen[#screen - 1]
t.ok(bar:find("b.txt", 1, true), "the row above the echo area: " .. bar)

t.keys "C-x o"
t.eq(shown(), "a.txt")
bar = lines()[#screen - 1]
t.ok(bar:find("a.txt", 1, true), "it follows focus: " .. bar)
t.eq(count "b.txt", 0)

local col = utf8.len(bar:sub(1, bar:find("a.txt", 1, true) - 1))
t.click { x = col * 8 + 4, y = #screen * 20 - 12 }
t.settle()
t.ok(shown() ~= "a.txt", "the selected window shows another buffer: " .. shown())
t.ok(lines()[#screen - 1]:find(shown(), 1, true), "which the one mode line names")
