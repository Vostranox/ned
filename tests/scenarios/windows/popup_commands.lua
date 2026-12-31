-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Popup commands hide, restore and select the last popup without disturbing the main layout.

local t = ned.test
t.area_keys()
t.file("guide.txt", "guide\n")
t.lua [[ scratch = ned.buffer.current() ]]
t.open "guide.txt"
t.lua [[
  guide = ned.buffer.current()
  ned.mode.set("help-page", guide)
  ned.window.current():set_buffer(scratch)
  ned.display_buffer(guide)
]]
t.eq(t.lua "return #ned.window.list()", 2)
t.keys "M-x popup.toggle RET"
t.eq(t.lua "return #ned.window.list()", 1, "hidden")
t.keys "M-x popup.select RET"
t.eq(t.lua "return #ned.window.list()", 2, "the last popup came back")
t.eq(t.lua "return ned.window.current().role", "popup", "selected")

t.keys "M-x window.quit RET"
t.eq(t.lua "return #ned.window.list()", 1, "quitting closes the popup")
t.eq(t.lua "return ned.buffer.current().name", "scratch", "the main window is selected again")

t.lua [[ ned.popup.select() ]]
t.keys "C-x 1"
t.eq(t.lua "return #ned.window.list()", 1)
t.eq(t.lua "return ned.window.current().buffer.name", "guide.txt", "the popup's buffer, maximized")
t.eq(t.lua "return ned.window.current().role", "window")

t.keys "M-x popup.toggle_type RET"
t.eq(t.lua "return ned.window.current().role", "popup", "the window's buffer became the popup")
t.keys "M-x popup.toggle_type RET"
t.eq(t.lua "return ned.window.current().role", "window", "and a window again")
t.eq(t.lua "return #ned.window.list()", 2, "below the other window")
