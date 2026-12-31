-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Normal-state cursor commands extend across lines or matches and edit all selections together.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set_many("normal", {
    h = "move.left", i = "move.right", a = "move.down", e = "move.up",
    c = "move.word_forward", d = "move.word_backward", n = "mark.set", t = "modal.insert",
    b = "undo.undo",
    ["8"] = "cursors.mark_next", ["9"] = "cursors.mark_previous",
    ["0"] = "cursors.unmark_next", ["7"] = "cursors.unmark_previous",
    ["3"] = "cursors.skip_next", ["2"] = "cursors.skip_previous",
    ["+"] = "move.buffer_start", ["ESC"] = "keyboard.quit_dwim",
  })
  ned.keymap.set("global", "C-c o", "cursors.mark_all_dwim")
  ned.keymap.set("global", "C-c f", "cursors.line_starts")
  ned.keymap.set("multiple-cursors", "C-t", "cursors.quit")
  ned.keymap.set("multiple-cursors", "M-/", "cursors.hide_unmatched_toggle")
  ned.keymap.set("only-cursor-lines", "C-t", "cursors.hide_unmatched_quit")
]]

local function state()
  return t.ext("clip", "state")
end

local function heads()
  local list = {}
  for _, s in ipairs(t.lua "return ned.view.current():selections()") do
    list[#list + 1] = tostring(s.head)
  end
  return table.concat(list, " ")
end

local function normal(text)
  t.lua [[ local b = ned.buffer.current(); b:delete(0, b:len()) ]]
  t.lua [[ ned.modal.enter("modeless") ]]
  t.type(text)
  t.lua [[ ned.modal.enter("normal") ]]
  t.keys "+"
end

for _, show in ipairs({ "C-t", "M-/" }) do
  normal "a\nb\nc\nd\ne\nf\ng\nh\ni\nj"
  t.keys("8 M-/ " .. show)
  t.eq(state().count, 2, "showing the lines keeps both cursors")
  t.keys "C-t"
  t.eq(state().count, 1, "the next quit removes the extra cursor")
end

normal "aaa\nbbb\nccc\nddd"
t.keys "i 8 8"
t.eq(state().count, 3)
t.eq(heads(), "1 5 9")
t.keys "t"
t.type "foo"
t.eq(state().text, "afooaa\nbfoobb\ncfoocc\nddd")
t.keys "ESC"
t.eq(state().count, 3, "the first ESC leaves insert state")
t.keys "ESC"
t.eq(state().count, 1, "the second leaves the extra cursors")
t.keys "b"
t.eq(state().text, "aaa\nbbb\nccc\nddd")
t.eq(state().count, 1, "the undo restores one cursor")

normal "aaa\nbbb\nccc\nddd\neee"
t.keys "a a 8 9"
t.eq(heads(), "4 8 12")
t.keys "0"
t.eq(heads(), "4 8")
t.keys "7"
t.eq(heads(), "8")
t.keys "0"
t.expect_echo "No cursors to be unmarked"

normal "ab\ncd"
t.keys "i 8 t RET ESC ESC"
t.eq(state().text, "a\nb\nc\nd")

normal "foo x foo y foo z foo"
t.keys "n c 8"
t.eq(state().count, 2)
t.eq(heads(), "3 9")
t.keys "3"
t.eq(heads(), "3 15", "the second match was skipped")
t.keys "8 8"
t.expect_echo "no more matches found."
t.keys "ESC"
t.eq(state().count, 3, "the first ESC deactivates the region")
t.eq(state().active, false)
t.keys "C-t"
t.eq(state().count, 1, "C-t in multiple-cursors leaves the cursors")

normal "foo x foo y foo z foo"
t.keys "C-e d n c 9"
t.eq(heads(), "15 21")
t.keys "2"
t.eq(heads(), "9 21", "the match before was skipped")
t.keys "ESC ESC"

normal "foo foobar foo_x foo"
t.keys "i C-c o"
t.eq(state().count, 2)
t.eq(heads(), "3 20")
t.eq(state().active, true)
t.keys "ESC ESC"

normal "one\ntwo\nthree"
t.keys "C-c f"
t.expect_echo "Mark a set of lines first"
t.keys "i n a a C-c f"
t.eq(heads(), "0 4 8")
t.eq(state().active, false)

t.keys "ESC"
normal "aa\nbb\ncc\n"
t.keys "C-x h C-c f"
t.eq(heads(), "0 3 6")
t.keys "ESC + n C-c f"
t.eq(state().count, 1, "an empty region: one line, one cursor")

normal "foo foobar\nfoo\n"
t.keys "i C-c o C-c o"
t.eq(heads(), "3 14", "not the `foo` of `foobar`")
t.keys "ESC ESC"

normal "abcd\nab\nabcd"
t.keys "i i i n a a C-u C-c o"
t.eq(state().text, "abcd\nab \nabcd")
t.eq(heads(), "3 8 12")
t.keys "ESC ESC"

t.lua [[
  local b = ned.buffer.current()
  b:delete(0, b:len())
  b:insert(0, string.rep("l\n", 10005))
]]
t.lua [[ ned.modal.enter("modeless") ]]
t.keys "C-x h C-c f"
t.ok(t.screen():find("Make 10005 cursors%?") ~= nil, "the question")
t.keys "n"
t.eq(state().count, 1)
