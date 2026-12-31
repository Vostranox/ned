-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Repeated kills append to one entry. An intervening command changes how undo treats prior undos.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set_many("normal", {
    h = "move.left", i = "move.right", a = "move.down", e = "move.up",
    c = "move.word_forward", d = "move.word_backward",
    x = "edit.kill_whole_line", X = "edit.kill_line_above", z = "edit.kill_word",
    w = "edit.kill_region_or_line", u = "clipboard.paste", y = "command.repeat",
    b = "undo.undo", B = "undo.redo", n = "mark.set", t = "modal.insert",
    ["+"] = "move.buffer_start", ["-"] = "move.buffer_end",
  })
]]

local function state()
  return t.ext("clip", "state")
end

local function normal(text)
  t.lua [[ local b = ned.buffer.current(); b:delete(0, b:len()) ]]
  t.lua [[ ned.modal.enter("modeless") ]]
  t.type(text)
  t.lua [[ ned.modal.enter("normal") ]]
  t.keys "+"
end

normal "aa\nbb\ncc\ndd"
t.keys "a x x"
t.eq(state().text, "aa\ndd")
t.eq(state().ring[1], "bb\ncc\n", "consecutive kills append")
t.keys "X"
t.eq(state().text, "dd")
t.eq(state().head, 0)

normal "one two three"
t.keys "z y"
t.eq(state().text, " three")
t.eq(state().ring[1], "one two")
t.keys "y"
t.eq(state().ring[1], "one two three", "a second repeat appends again")

normal "1\n2\n3\n4\n5\n6\n7\n8\n"
t.keys "C-u 3 x C-u 1 y y"
t.eq(state().text, "6\n7\n8\n", "the next repeat keeps the replacement count")

normal "a b c d e f g"
t.keys "c y y"
t.eq(state().head, 5)
t.keys "+ C-u 2 c y"
t.eq(state().head, 7, "the repeat takes the count again")
t.keys "C-x z"
t.eq(state().head, 11, "C-x z repeats")
t.keys "z"
t.eq(state().head, 13, "and its final key repeats again")

normal "abcdef\nabcdef\nx\nabcdef"
t.lua "ned.view.current():set_selections({ 5 })"
t.keys "a y y"
t.eq(state().head, 21, "the repeated motion remembers column five across a short line")

normal ""
t.keys "t"
t.type "one"
t.keys "ESC t"
t.type " two"
t.keys "ESC"
t.eq(state().text, "one two")
t.keys "B"
t.expect_echo "No undone changes to redo"
t.keys "b"
t.expect_echo "Undo"
t.eq(state().text, "one")
t.keys "b"
t.eq(state().text, "")
t.keys "n b"
t.eq(state().text, "one", "after another command, an undo undoes the last undo")
t.keys "b"
t.eq(state().text, "one two", "and goes on undoing the undos")
t.keys "n C-u 2 b"
t.eq(state().text, "", "a count walks two steps")

normal "keep"
t.keys "n c w"
t.eq(state().text, "")
t.keys "b u"
t.eq(state().text, "keepkeep", "the kill is undone, then the kill yanked at point")

normal "aa\nbb\ncc\n"
t.keys "a a i X X"
t.eq(state().text, "cc\n")
t.eq(state().ring[1], "bb\naa\n", "the second kill appends")
t.eq(state().head, 0)

t.keys "M-y"
t.ok(t.screen():find("Yank from kill-ring", 1, true), "M-y opens the kill-ring picker")
t.keys "C-g"

normal "abc"
t.keys "z n b"
t.eq(state().text, "abc")
t.eq(t.lua "return ned.buffer.current():text()", "abc", "the kill in the region is undone")
t.expect_echo "Undo in region"

t.lua [[ ned.modal.enter("modeless") ]]
t.keys "C-u 4 0 0 0 0 0 0 0 0 0 0 a"
t.expect_echo "A count of 40000000000 asks for more than 64 MiB of text"
t.eq(state().text, "abc")
t.keys "C-u 4 0 0 0 0 0 0 0 0 0 0 RET"
t.expect_echo "A count of 40000000000 asks for more than 64 MiB of text"
t.eq(state().text, "abc", "the electric `RET` takes the count and its guard too")
