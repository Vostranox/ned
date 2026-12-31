-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Rectangle insertion accounts for padding and newlines and undoes the whole block in one step.

local t = ned.test
t.scheme "emacs"
t.lua [[ ned.opt.indent.tabs = false ]]

-- The rows and padding fit the budget. Adding the line breaks exceeds it by one byte.
t.open(t.file("rows.txt", ("x\n"):rep(4096) .. "x"))
t.keys "C-SPC M-> C-x r M-w M-< C-x SPC M-> C-x r s a"
t.settle()
local wide = ("z"):rep(16382)
t.open(t.file("wide.txt", wide .. "keep"))
t.lua [[ ned.view.current():set_selections({16382}) ]]
t.keys "C-x r i a"
t.settle()
t.expect_echo "Rectangle requires more than 64 MiB of text"
t.expect_text("wide.txt", wide .. "keep")
t.keys "C-SPC C-e C-x r y"
t.settle()
t.expect_echo "Rectangle requires more than 64 MiB of text"
local state = t.ext("clip", "state")
t.eq(state.text, wide .. "keep")
t.ok(state.active and state.mark == #wide and state.head == #wide + 4, "the region survives a refused yank")

t.open(t.file("short.txt", ("z"):rep(20)))
t.keys "C-e C-x r i a"
t.settle()
t.expect_text("short.txt", ("z"):rep(20) .. "x" .. ("\n" .. (" "):rep(20) .. "x"):rep(4096))
t.keys "C-x u"
t.expect_text("short.txt", ("z"):rep(20))

t.open(t.file("block.txt", "abc\ndef"))
t.keys "C-SPC C-n C-f C-x r M-w M-< C-f C-x SPC C-n C-f C-y"
t.settle()
t.expect_text("block.txt", "aac\nddf")
t.keys "C-x u"
t.expect_text("block.txt", "abc\ndef")

t.open(t.file("case.txt", "abc\ndef\nghi"))
t.keys "C-f C-x SPC C-n C-n C-f C-x C-u"
t.expect_text("case.txt", "aBc\ndEf\ngHi")

t.lua [[
  ned.snippet.define { key = "col", body = "${1:Z}" }
  ned.keymap.set("global", "<f8>", "snippet.insert")
]]
t.open(t.file("guard.txt", "abc\ndef"))
t.lua [[ ned.buffer.current():set_span(5, 6, { read_only = true }) ]]
t.keys "C-f C-x SPC C-n C-f"
for _, keys in ipairs { "C-x C-u", "<f8> c o l RET" } do
  t.keys(keys)
  t.settle()
  t.expect_echo "Text is read-only"
  t.expect_text("guard.txt", "abc\ndef")
  local s = t.ext("clip", "state")
  t.ok(s.rect and s.active and s.count == 1 and s.mark == 1 and s.head == 6)
end

t.open(t.file("fields.txt", "abc\nx\nabc"))
t.keys "C-f C-f C-x SPC M-> <f8> c o l RET"
t.settle()
t.expect_text("fields.txt", "abZ\nx Z\nabZ")
t.type "Q"
t.expect_text("fields.txt", "abQ\nx Q\nabQ")

t.open(t.file("column.txt", "abc\nabcb\nabc"))
t.keys "C-f C-x SPC C-n C-n C-f C-c C-< b RET"
t.settle()
t.type "X"
t.expect_text("column.txt", "aXc\naXcb\naXc")
