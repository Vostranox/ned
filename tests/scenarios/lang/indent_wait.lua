-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Keep the parse pending while a script changes the window or its cursors.
local t = ned.test
t.area_keys()
t.open(t.file("start.py", "# x    "))
t.settle()
t.lua [[
  original = ned.buffer.current()
  other = ned.buffer.create { name = "other", text = "ABCDEFG\nsecond" }
  ned.opt.editing.comment_continue = "all"
]]

local function prepare(text, head)
  t.lua(([[
    local view = ned.view.current()
    view:set_buffer(original)
    ned.syntax.hold { full = true }
    original:replace(0, original:len(), %q)
    view:set_selections({ %d })
  ]]):format(text, head))
end

local changed = "The buffer changed while the edit was prepared"

local function start(command)
  t.lua(([[
    result = nil
    ned.spawn(function()
      local ok, err = pcall(ned.command.run, %q)
      result = ok or err.message
    end)
  ]]):format(command))
  t.eq(t.lua "return result", nil, command .. " is waiting")
end

local function switch(expected)
  t.lua [[
    local view = ned.view.current()
    view:set_buffer(other)
    view:set_selections({ { head = 8, mark = other:len() } })
    ned.syntax.hold {}
  ]]
  t.settle()
  t.expect_text("other", expected or "ABCDEFG\nsecond")
  t.eq(t.lua "return ned.view.current():selections()[1].head", 8, "point in the other buffer")
end

-- The blanks at 3..7 in the first buffer line up with DEFG in the second.
prepare("# x    ", 7)
start("edit.newline_no_comment")
t.expect_text("start.py", "# x    \n")
switch()
t.eq(t.lua "return result", changed)
t.expect_text("start.py", "# x    \n")

prepare("# x    \nother", 7)
start("edit.newline_no_comment")
t.lua [[
  ned.view.current():set_selections({ { head = 9, mark = 14 } }, { region = "active" })
  ned.syntax.hold {}
]]
t.settle()
t.expect_text("start.py", "# x    \n\nother")
t.eq(t.lua "return result", changed)

prepare("# x    ", 7)
start("edit.newline_no_comment")
t.lua [[
  original:replace(0, 3, "# y")
  ned.syntax.hold {}
]]
t.settle()
t.expect_text("start.py", "# y    \n")
t.eq(t.lua "return result", changed)

-- Let the first wait time out. Trimming the old line starts a second wait.
prepare("if x:   ", 8)
start("edit.newline_no_comment")
t.advance(30)
t.expect_text("start.py", "if x:\n")
t.eq(t.lua "return result", nil, "waiting to indent the new line")
switch()
t.eq(t.lua "return result", changed)

prepare("# comment\n", 9)
start("edit.electric_newline")
switch()
t.eq(t.lua "return result", changed)
t.expect_text("start.py", "# comment\n")

local indented = "ABCDEFG\n    second"
t.lua [[ other:insert(8, "    ") ]]
for _, command in ipairs { "edit.indent_for_tab", "edit.indent_region" } do
  prepare("if x:\nwork()", 6)
  t.lua [[ ned.view.current():set_selections({ { head = 6, mark = original:len() } }) ]]
  start(command)
  switch(indented)
  t.eq(t.lua "return result", changed, command)
end

for _, command in ipairs { "edit.open_line_above", "edit.open_line_below" } do
  prepare("if x:\nwork()", command == "edit.open_line_above" and 6 or 0)
  start(command)
  switch(indented)
  t.eq(t.lua "return result", changed, command)
  t.expect_text("start.py", "if x:\n\nwork()")
end

-- A typed colon schedules a separate edit to dedent the else.
local body = "if x:\n    work()\n    else"
prepare(body, #body)
t.type ":"
switch(indented)
t.expect_text("start.py", body .. ":")

prepare("if x:   ", 8)
start("edit.newline_no_comment")
t.lua "ned.syntax.hold {}"
t.settle()
t.eq(t.lua "return result", true)
t.expect_text("start.py", "if x:\n    ")
