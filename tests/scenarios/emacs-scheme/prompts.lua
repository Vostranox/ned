-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The arrows and page keys move in a list. Without one, C-n and C-p move by lines before they reach the history.

local t = ned.test
t.scheme "emacs"
t.file(".project", "")
for i = 1, 60 do
  t.file(("list/file%02d.txt"):format(i), "")
end
t.open(t.file("start.txt", "one two\n"))

local function press(keys)
  t.keys(keys)
  t.settle()
end
local function chosen()
  return t.lua [[ return ned.picker.session().current ]]
end
local function text()
  return t.lua [[ return ned.buffer.current():text() ]]
end

press "M-m SPC"
t.type "file"
t.settle()
local first = chosen()
press "<down>"
local second = chosen()
t.ok(first and second ~= first, "Down moved in the list")
press "<up>"
t.eq(chosen(), first)
press "<next>"
local page = chosen()
t.ok(page ~= first and page ~= second, "a page down")
press "<prior>"
t.eq(chosen(), first)
press "C-v M-v"
t.eq(chosen(), first)
t.eq(t.lua [[ return ned.picker.session().input ]], "file")
press "C-g"

t.config [[
  ned.command.define("test.ask", {
    doc = "Ask for text with a history.",
    run = function(cx) cx.buffer:insert(ned.prompt.text { prompt = "Text: ", history = "test" } .. ";") end,
  })
  ned.keymap.set("global", "<f5>", "test.ask")
]]
press "<f5> e a r l i e r RET <f5> a C-q C-j b C-p x"
t.eq(text(), "Text: ax\nb")
press "C-p"
t.eq(text(), "Text: earlier")
press "C-n C-n y"
t.eq(text(), "Text: ax\nby")
t.keys "TAB"
t.expect_echo "No completions here"
press "C-g"

press "M-m c h"
local label = text()
t.type "make one"
press "C-a M-d"
t.eq(text(), label .. " one", "M-d deletes a word")
press "C-c C-d"
t.ok(t.lua [[ return ned.picker.session() ~= nil ]], "asks for the directory")
press "C-g C-g"
t.eq(t.lua [[ return ned.buffer.current().name ]], "start.txt")
