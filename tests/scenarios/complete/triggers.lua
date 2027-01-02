-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Automatic completion obeys the configured trigger and leaves unhandled keys to the editor.

local t = ned.test
t.open(t.file("work.txt", "format forest\n"))
t.lua [[ local v = ned.view.current() v:set_selections({ v.buffer:len() }) ]]

local function second_line()
  for row in t.screen():gmatch("[^\n]*") do
    local text = row:match("^%s*2%s+(.-)%s*$")
    if text then
      return text
    end
  end
  return ""
end

local function popup_open()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name == "completion-popup" then return true end
    end
    return false
  ]]
end

local function retype(text, settle)
  t.lua [[
    local b = ned.buffer.current()
    local start = b:pos({ line = 2 })
    b:delete(start, b:len())
    ned.view.current():set_selections({ start })
  ]]
  t.type(text)
  if settle ~= false then
    t.settle()
  end
end

retype "for"
t.advance(500)
t.settle()
t.eq(second_line(), "for", "the default shows no inline suggestion")
t.ok(not popup_open(), "and no popup")

t.lua [[ ned.opt.completion.auto = "inline" ]]
retype "for"
t.eq(second_line(), "forest", "inline: the rest of the first candidate, the nearest word")
t.eq(t.buffer("work.txt"), "format forest\nfor", "which is not in the buffer")
t.keys "TAB"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nforest", "TAB inserts it")

-- Both cursors accept the same word, but the primary already has its ending.
t.lua [[
  local b = ned.buffer.current()
  local start = b:pos({ line = 2 })
  b:delete(start, b:len())
  b:insert(start, "st\n")
  ned.view.current():set_selections({ start, b:len() }, { primary = 1 })
]]
t.type "for"
t.settle()
t.eq(second_line(), "forest", "the suggestion only shows the missing e")
t.eq(t.buffer("work.txt"), "format forest\nforst\nfor")
t.keys "TAB"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nforest\nforest")

retype "fo"
t.eq(second_line(), "fo", "fewer than completion.inline_min_chars characters show nothing")

local ok, err = t.config [[ ned.opt.completion.auto = "inline_unique" ]]
t.ok(ok, err)
t.eq(t.lua "return ned.opt.completion.auto", "inline_unique")
retype "for"
t.eq(second_line(), "for", "two candidates left: nothing under inline_unique")
t.type "m"
t.settle()
t.eq(second_line(), "format", "one left: its rest, at")
t.eq(t.buffer("work.txt"), "format forest\nform", "the suggestion is not in the buffer")
t.keys "TAB"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nformat")

ok, err = t.config [[ ned.opt.completion.auto = true ]]
t.eq(ok, false, "a boolean is refused")
t.ok(err:find("expected one of off, popup, inline, inline_unique, got true", 1, true), err)
t.eq(t.lua "return ned.opt.completion.auto", "inline_unique", "and the value stays")

t.lua [[ ned.opt.completion.auto = "popup" ]]
-- Starting a macro cancels a popup even if the recording ends before the timer fires.
for _, keys in ipairs({ "<f3>", "<f3> <f4>" }) do
  retype("for", false)
  t.keys(keys)
  t.advance(250)
  t.settle()
  t.ok(not popup_open(), "no pending popup after " .. keys)
  if keys == "<f3>" then
    t.keys "<f4>"
  end
end

-- The timer has fired, but the popup still waits for the next edit.
t.lua [[
  ned.opt.completion.popup_reveal = "typing"
  ned.keymap.set("global", "<f5>", "complete.at_point")
]]
retype "for"
t.keys "<f3> m"
t.settle()
t.ok(not popup_open(), "recording also cancels the automatic request after its delay")
t.keys "<f5>"
t.settle()
t.keys "a"
t.settle()
t.ok(popup_open(), "a manual request still follows typing during recording")
t.keys "C-RET <f4>"
t.lua [[ ned.opt.completion.popup_reveal = "always" ]]

retype("for", false)
t.ok(not popup_open(), "the auto popup waits for its delay")
t.advance(250)
t.settle()
t.ok(popup_open(), "and opens after it")
t.keys "RET"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nfor\n", "RET with no candidate current is a newline")
t.ok(not popup_open(), "and the popup closed")
t.type "for"
t.advance(250)
t.settle()
t.ok(popup_open(), "typing opens it again")
t.keys "C-n"
t.settle()
t.keys "RET"
t.settle()
t.eq(t.buffer("work.txt"), "format forest\nfor\nforest", "after C-n moved to a candidate RET inserts it")

for _, kind in ipairs({ "popup", "inline" }) do
  t.lua(('ned.opt.completion.auto = %q'):format(kind))
  retype("for")
  local command = kind == "popup" and "completion.accept" or "completion.inline_accept"
  if kind == "popup" then
    t.ok(popup_open())
    t.keys "C-n"
    t.settle()
  end
  t.keys "M-x"
  t.settle()
  t.type(command)
  t.settle()
  t.eq(t.lua "return ned.picker.session().current", command)
  t.keys "RET"
  t.settle()
  t.eq(t.buffer("work.txt"), "format forest\nforest", kind .. " accepts the original suggestion")
  t.ok(not popup_open())
end

t.lua [[ ned.opt.completion.auto = "off" ]]
retype "for"
t.advance(500)
t.settle()
t.ok(not popup_open(), "off again, nothing opens")

t.lua [[ ned.opt.completion.auto = "popup" ]]
t.open(t.file("main.rs", "fn f() {\n    format(forest);\n    \n}\n"))
t.lua [[ local v = ned.view.current() v:set_selections({ v.buffer:pos({ line = 3 }) + 4 }) ]]
t.type "for"
t.advance(250)
t.settle()
t.ok(popup_open(), "the auto popup in code")
t.keys "RET"
t.settle()
t.eq(t.buffer("main.rs"), "fn f() {\n    format(forest);\n    for\n    \n}\n", "RET is the electric newline")
t.lua [[ ned.opt.completion.auto = "off" ]]

-- The nearest candidate, count, is already present around the primary cursor.
-- Only counter has a visible extension, so it also qualifies for inline_unique.
for _, mode in ipairs { "inline", "inline_unique" } do
  local name = mode .. ".txt"
  t.open(t.file(name, "counter count\nnt\n"))
  t.lua(('ned.opt.completion.auto = %q'):format(mode))
  t.lua [[
    local b = ned.buffer.current()
    ned.view.current():set_selections({ b:pos({ line = 2 }), b:len() }, { primary = 1 })
  ]]
  t.type "cou"
  t.settle()
  t.eq(second_line(), "counter", mode .. " skips the complete word")
  t.keys "TAB"
  t.settle()
  t.expect_text(name, "counter count\ncounter\ncounter")
end
