-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Completion key schemes decide which keys accept a candidate and which fall through.

local t = ned.test
t.config [[ ned.keymap.set("global", "C-f", "complete.at_point") ]]
t.open(t.file("work.txt", "format forest\n"))

local function popup_open()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name == "completion-popup" then return true end
    end
    return false
  ]]
end

local function retype(text)
  t.lua [[
    local b = ned.buffer.current()
    local start = b:pos({ line = 2 })
    b:delete(start, b:len())
    ned.view.current():set_selections({ start })
  ]]
  t.type(text)
  t.settle()
end

local function after(keys)
  retype "for"
  t.keys "C-f"
  t.settle()
  t.ok(popup_open(), "C-f opens the popup before " .. keys)
  t.keys(keys)
  t.settle()
  return t.buffer("work.txt")
end

t.lua [[ ned.opt.completion.keys = "tab_only" ]]
t.eq(after "TAB", "format forest\nforest", "tab_only: TAB inserts the first, the nearest word")
t.eq(after "RET", "format forest\nfor\n", "tab_only: RET is a newline")
t.ok(not popup_open(), "which ended the completion")
t.eq(after "C-RET", "format forest\nforest", "tab_only: C-RET inserts")

t.lua [[ ned.opt.completion.keys = "tab_and_go" ]]
t.eq(after "RET", "format forest\nfor\n", "tab_and_go: no row is current, RET is a newline")
t.eq(after "TAB TAB RET", "format forest\nformat", "TAB moves to the next row, RET inserts it")
t.eq(after "TAB TAB TAB RET", "format forest\nfor\n", "past the last, none is current again")
t.eq(after "C-RET", "format forest\nforest", "tab_and_go: C-RET inserts the first")

t.lua [[ ned.opt.completion.keys = "tab_and_enter" ]]
t.eq(after "RET", "format forest\nforest", "tab_and_enter: RET inserts the first")
t.eq(after "<up> RET", "format forest\nfor\n", "moving above the first row returns to the input")
t.eq(after "C-<home> RET", "format forest\nfor\n", "first on the first row returns to the input")
t.eq(after "C-n C-RET", "format forest\nformat", "C-RET inserts the current row")

t.lua [[ ned.opt.completion.auto = "inline" ]]
retype "for"
t.keys "M-n"
t.settle()
t.expect_echo("Completion suggestion 2 out of 2")
t.keys "TAB"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nformat", "TAB inserts the suggestion shown")
t.lua [[ ned.opt.completion.auto = "off" ]]
