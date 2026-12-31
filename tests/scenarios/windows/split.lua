-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A split places the new window beside or below the original with the same buffer.

local t = ned.test
t.area_keys()
t.type "hello"
t.keys "C-x 3 C-x o C-x 2"
t.eq(t.lua "return #ned.window.list()", 3)
t.eq(t.lua "return ned.window.list()[1]:geometry().cols", 40, "side by side, half each")
t.eq(t.lua "return ned.window.list()[2]:geometry().rows", 11, "stacked, half each")
t.expect_screen "split"
t.eq(t.lua "return ned.window.current():split('below', 5):geometry().rows", 5, "a split of the size asked")
t.eq(t.lua "return ned.window.current():geometry().rows", 6, "the window keeps the rest")
t.keys "C-x +"
t.eq(t.lua "return ned.window.list()[2]:geometry().rows", 7, "three stacked windows of seven rows")
t.keys "C-x 0"
t.eq(t.lua "return #ned.window.list()", 3)
t.keys "C-x 1"
t.eq(t.lua "return #ned.window.list()", 1)
t.expect_text("scratch", "hello")
