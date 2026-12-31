-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, clip, proc

-- The leader opens the same groups in a terminal. While you read one, the usual keys count, scroll and select.

local t = ned.test
t.scheme "emacs"
if t.term.engine() ~= "ghostty" or t.windows then return end
t.resize(120, 40)
t.open(t.file("work/notes.txt", "notes\n"))
local file = t.file("received", "")
local function mark(letter)
  return "\\e]133;" .. letter .. "\\a"
end
local function ran(command, output)
  return mark "A" .. "$ " .. mark "B" .. command .. "\r\n" .. mark "C" .. output .. "\r\n" .. mark "D"
end
local argv = t.recorder(file, ran("first", "one") .. ran("second", "two") .. mark "A", mark "B")
local name = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "shell", placement = "window" }:buffer().name
]]):format(t.source(argv)))
t.ok(t.term.wait_screen(name, "ready", 10000), "the program runs")

local function press(keys)
  t.keys(keys)
  t.settle()
end
local function state()
  return t.lua [[ return ned.modal.current() ]]
end
local function line()
  return t.lua [[
    local w = ned.window.current()
    return w.buffer:line(w.buffer:line_col(w:selections()[1].head).line)
  ]]
end

press "M-m"
local hints = t.buffer "key-hints" or ""
for key, group in pairs { a = "Agents", e = "Edit", i = "Pins", k = "Cursors", p = "Project", t = "Terminals", w = "Windows" } do
  t.eq(hints:match(key .. " → (%S+)"), "+" .. group, hints)
end
press "t"
hints = t.buffer "key-hints" or ""
for key, command in pairs { ["2"] = "terminal.split", e = "terminal.edit_input", s = "terminal.switch", z = "terminal.zoom" } do
  t.ok(hints:find(key .. " → " .. command, 1, true), hints)
end
press "y"
t.eq(t.ext("clip", "state").ring[1], "two", "copied the last output")
press "M-m SPC"
t.eq(t.lua [[ local s = ned.picker.session() return s and s.picker ]], "find", "finds a file as everywhere")
press "C-g"
press "M-m p f"
t.ok(t.lua [[ return ned.picker.session() ~= nil ]], "opens Project")
press "C-g"

press "M-m ["
t.eq(state(), "copy")
press "C-c C-p C-c C-p"
t.eq(line(), "$ second")
press "C-c C-p"
t.eq(line(), "$ first")
press "C-c C-n"
t.eq(line(), "$ second")
press "C-c M-o M-w"
t.eq(t.ext("clip", "state").ring[1], "two")
press "<"
t.eq(line(), "$ first")
press "C-u 2 C-n"
t.eq(line(), "$ second", "C-u counts")
press "C-l l u , ."
t.eq(state(), "copy", "still reading")
press "C-g"
t.eq(state(), "char")
t.term.type "x"
t.eq(t.term.wait_bytes(file, "x", 10000), "x", "nothing was pasted into the program")

t.lua(("ned.option.set('terminal.shell', %q)"):format(t.command_line(t.shell("$ "))))
press "M-m t 3"
t.eq(t.lua [[ return #ned.window.list() ]], 2, "split beside")
press "M-m t z"
t.eq(t.lua [[ return #ned.window.list() ]], 1, "zoomed")
press "M-m t z"
t.eq(t.lua [[ return #ned.window.list() ]], 2, "and back")
