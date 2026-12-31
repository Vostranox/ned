-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

local t = ned.test
t.scheme "emacs"
t.config [[
  ned.keymap.set("global", "<f5>", "edit.count_words")
  ned.keymap.set("global", "<f6>", "replace.regexp")
  ned.keymap.set("global", "<f7>", "search.in_region")
  ned.keymap.set("search", "<f7>", "search.in_region")
]]
t.open(t.file("block.txt", "abc\ndef\nghi"))
t.keys "C-f C-x SPC C-n C-n C-f <f5>"
t.settle()
t.expect_echo "Region has 3 lines, 3 sentences, 3 words, and 3 characters"
for _, key in ipairs { "<f6>", "M-%", "C-M-%" } do
  t.keys(key)
  t.settle()
  t.expect_echo "Replace needs a continuous selection"
  t.expect_text("block.txt", "abc\ndef\nghi")
end

for _, keys in ipairs { "<f7>", "C-s b <f7>" } do
  t.keys(keys)
  t.settle()
  t.expect_echo "Search needs a continuous selection"
  local s = t.ext("clip", "state")
  t.ok(s.active and s.rect and s.mark == 1 and s.head == 10)
  t.keys "M-%"
  t.settle()
  t.expect_echo "Replace needs a continuous selection"
  t.expect_text("block.txt", "abc\ndef\nghi")
end

t.open(t.file("row.txt", "abc\nbex\nghi"))
t.keys "C-f C-x SPC C-f <f7> b M-% z RET !"
t.settle()
t.expect_text("row.txt", "azc\nbex\nghi")
