-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.resize(81, 13)
t.open(t.file("memo.txt", "untouched\n"))
t.keys "M-x buffer.describe RET SPC"
t.settle()
local down = t.lua "return ned.window.current():visible_range().first_line"
t.keys "S-SPC"
t.settle()
t.ok(t.lua("return ned.window.current():visible_range().first_line") < down)
t.keys "q"
t.resize(98, 40)
for _ = 1, 9 do
  t.keys "C-x 2 M-x window.balance RET"
  t.settle()
end
t.resize(98, 10)
local function visit_help()
  local caller = t.lua "return ned.view.current().id"
  local buffer = t.lua "return ned.buffer.current().id"
  local tabs = t.lua "return #ned.tab.list()"
  t.keys "M-x keys.reference RET"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().name", "Help")
  t.keys "q"
  t.settle()
  t.eq(t.lua "return #ned.tab.list()", tabs)
  t.eq(t.lua "return ned.view.current().id", caller)
  t.eq(t.lua "return ned.buffer.current().id", buffer)
end

t.lua [[ned.view.current():set_selections({{mark = 1, head = 5}}, {region = "active"})]]
visit_help()
local selection = t.lua "return ned.view.current():selections()[1]"
t.eq(selection.head, 5)
t.eq(selection.mark, 1)
t.keys "M-w"
t.eq(t.lua "return (ned.kill.get())", "ntou")

local dir = t.file("folder/first.txt", ""):match("^(.*)/first%.txt$")
t.file("folder/second.txt", "")
t.lua(("ned.dir.open(%q)"):format(dir))
t.settle()
t.eq(t.lua "return ned.buffer.current().kind", "dir")
visit_help()
t.keys "n"
t.settle()
t.eq(t.lua "return ned.buffer.current().kind", "dir")
t.expect_text("memo.txt", "untouched\n")
