-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Touchpad motion accumulates partial rows at Firefox's 4× rate. Wheel notches use whole lines.

local t = ned.test
t.scheme "ned-adv360"

local lines = {}
for i = 1, 200 do
  lines[#lines + 1] = ("line %03d"):format(i)
end
t.file("long.txt", table.concat(lines, "\n") .. "\n")
t.open "long.txt"

local function top()
  return tonumber((t.screen():match("^[^\n]*") or ""):match("line%D*(%d+)"))
end

t.eq(top(), 1, "the first line on top")
t.ext("pointer", "axis", 50)
t.eq(top(), 11, "50 px of travel move the text 200 px: ten rows")
t.ext("pointer", "axis", -25)
t.eq(top(), 6, "back by five rows")

t.lua "ned.opt.mouse.touchpad_scroll_factor = 0.5"
t.ext("pointer", "axis", 50)
t.eq(top(), 11, "half as far under touchpad_scroll_factor 0.5")
t.lua "ned.opt.mouse.touchpad_scroll_factor = 1.0"

t.ext("pointer", "notch", 1)
t.eq(top(), 14, "a notch scrolls three rows")
t.lua "ned.opt.mouse.wheel_scroll_lines = 5"
t.ext("pointer", "notch", 1)
t.eq(top(), 19, "five under wheel_scroll_lines 5")
t.ext("pointer", "notch", -1)
t.eq(top(), 14, "and back")

t.ext("pointer", "axis", 3)
t.eq(top(), 14, "3 px move the text 12 px: less than a row waits")
t.ext("pointer", "axis", 3)
t.eq(top(), 15, "the fractions add up to a row")
