-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Replacement templates evaluate Lua per match and expand references only outside Lua strings.

local t = ned.test
t.area_keys()
t.config [[
  ned.opt.regex.syntax = "emacs"
  ned.keymap.set("global", "<f6>", "replace.regexp")
]]

local function set_text(text)
  t.lua(([[
    local b = ned.buffer.current()
    b:delete(0, b:len())
    b:insert(0, %q)
    ned.view.current():set_selections({ 0 })
  ]]):format(text))
end

-- While a question is open, the prompt owns the current buffer.
local function text()
  return t.buffer "scratch"
end

set_text "a1 b2 c3 d4\n"
t.keys "C-M-%"
t.type [[\([a-z]\)\([0-9]\)]]
t.keys "RET"
t.type [[\,(\1:upper() .. \#2 * 2 .. "#" .. \#)]]
t.keys "RET"
t.ok(t.screen():find("Query replacing regexp", 1, true), t.screen())
t.keys "y"
t.eq(text(), "A2#0 b2 c3 d4\n", "y replaced with the expression's value")
t.keys "!"
t.eq(text(), "A2#0 B4#1 C6#2 D8#3\n", "! evaluated each of the rest")
t.eq(t.echo(), "Replaced 4 occurrences")

set_text "x yy zzz\n"
t.keys "C-M-%"
t.type "[a-z]+"
t.keys "RET"
t.type [[\,(#\&)]]
t.keys "RET"
t.keys "!"
t.eq(text(), "1 2 3\n")

set_text "a b\n"
t.keys "C-M-%"
t.type [[\([ab]\)]]
t.keys "RET"
t.type [==[\,( [[)\1]] .. [=[(\&]=] .. \1)]==]
t.keys "RET !"
t.eq(text(), [[)\1(\&a )\1(\&b]] .. "\n")

set_text "q\n"
t.keys "C-M-%"
t.type "q"
t.keys "RET"
t.type [[\,(error("no way"))]]
t.keys "RET"
t.keys "y"
t.eq(text(), "q\n", "nothing was replaced")
t.ok((t.echo() or ""):find("no way", 1, true), t.echo())

-- Automatic replacements search the original text, even when a deletion
-- exposes a new match at the start of a line.
set_text "aaa\naaa\n"
t.keys "<f6>"
t.type "^a"
t.keys "RET"
t.type [[\,("")]]
t.keys "RET"
t.settle()
t.eq(text(), "aa\naa\n")
t.keys "M-x undo.undo RET"
t.settle()
t.eq(text(), "aaa\naaa\n", "one undo restores both lines")

-- A zero-width match at the end of a replacement must not count twice.
set_text "aaa"
t.keys "<f6>"
t.type "a*"
t.keys "RET"
t.type [[\,(\#)]]
t.keys "RET"
t.settle()
t.eq(text(), "0")

for _, command in ipairs { "<f6>", "C-M-%" } do
  set_text "a a a"
  t.keys(command .. " a RET")
  t.type [[\,(\# < 2 and "x" or error("last failed"))]]
  t.keys "RET"
  if command == "C-M-%" then t.keys "y !" end
  t.settle()
  t.expect_echo_match "last failed"
  t.eq(text(), command == "C-M-%" and "x a a" or "a a a", "only individually approved edits remain")
end

-- Even after yielding to the editor, a protected last match blocks the batch.
local many = string.rep("a ", 70) .. "a"
set_text(many)
t.lua [[
  local b = ned.buffer.current()
  b:set_span(b:len() - 1, b:len(), { read_only = true })
]]
t.keys "<f6> a RET"
t.type [[\,(\#)]]
t.keys "RET"
t.settle()
t.expect_echo_match "read%-only"
t.eq(text(), many)
