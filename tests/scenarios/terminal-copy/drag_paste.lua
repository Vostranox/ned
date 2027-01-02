-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip
-- Mouse selection keeps file and terminal paste history separate. Typing follows a slow paste.

local t = ned.test
if t.term.engine() ~= "ghostty" then return end
t.scheme "emacs"
t.config [[
  ned.keymap.set("terminal-input", "<f8>", "clipboard.paste")
  ned.keymap.set("global", "<f8>", "clipboard.paste")
]]
local file = "pasted.txt"
t.open(t.file(file, ""))

local function recorder(name, prefix)
  local log = t.file(name .. ".log", "")
  local buffer = t.lua(("return ned.terminal.open{cmd=%s, name=%q, placement='window'}:buffer().name")
    :format(t.source(t.recorder(log, prefix)), name))
  t.ok(t.term.wait_screen(buffer, "ready", 10000), name .. " is ready")
  return buffer, log
end

local source = recorder("source", "one two three ")
local target, log = recorder("target", "\\e[?2004h")
local function show(name)
  t.lua(("ned.window.current():set_buffer(ned.buffer.get(%q))"):format(name))
end

local function drag(first, last)
  show(source)
  t.ext("pointer", "press",   { buffer = source, row = 0, col = first })
  t.ext("pointer", "move",    { buffer = source, row = 0, col = last })
  t.ext("pointer", "release", { buffer = source, row = 0, col = last })
end

local text, bytes = "", ""
local function paste_file(value)
  show(file)
  t.keys "<f8>"
  t.ext("clip", "wait")
  text = text .. value
  t.eq(t.buffer(file), text, "clipboard.paste in the file")
end

local function paste_terminal(value)
  show(target)
  t.term.type "<f8>"
  bytes = bytes .. "\27[200~" .. value .. "\27[201~"
  t.eq(t.term.wait_bytes(log, bytes, 5000), bytes, "clipboard.paste reaches the other program")
end

for _, backend in ipairs({ "memory", "without_primary" }) do
  if backend == "without_primary" then t.ext("clip", backend) end
  drag(0, 3)
  paste_file("one")
  paste_terminal("one")
  t.lua [[ ned.kill.new("older kill") ]]
  drag(4, 7)
  paste_terminal("two")
  paste_file("two")
  t.eq(t.ext("clip", "clipboard"), "two", "the system clipboard holds the drag")
  drag(8, 13)
  t.ext("clip", "wait_for", "three")
  t.ext("clip", "copy_elsewhere", "browser")
  paste_file("browser")
  t.ext("clip", "copy_elsewhere", "other window")
  paste_terminal("other window")
end

show(file)
t.ext("pointer", "press",   { buffer = file, row = 0, col = 0 })
t.ext("pointer", "move",    { buffer = file, row = 0, col = 3 })
t.ext("pointer", "release", { buffer = file, row = 0, col = 3 })
t.ok(t.ext("clip", "state").active, "the mouse selected text")
t.keys "M-y"
t.ext("clip", "wait")
t.ok(t.lua [[ return ned.picker.session() ~= nil ]], "a terminal paste leaves no file yank to replace")
t.eq(t.buffer(file), text, "the mouse selection survives opening the picker")
t.keys "C-g"

local plain = "yank.txt"
t.open(t.file(plain, ""))
t.lua [[ ned.kill.new("previous") ned.kill.new("newest") ]]
t.keys "<f8>"
t.ext("clip", "wait")
t.keys "C-u 1 M-y"
t.eq(t.buffer(plain), "previous", "a file paste records its yank")

show(target)
t.ext("clip", "copy_elsewhere", "other window")
t.ext("clip", "slow", 200)
t.term.type "<f8> x"
bytes = bytes .. "\27[200~other window\27[201~x"
t.eq(t.term.wait_bytes(log, bytes, 5000), bytes, "typing stays behind the slow paste")
