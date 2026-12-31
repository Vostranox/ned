-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Block edits pad short lines and follow the corner positions in tests/scenarios/rect/oracle/.

local t = ned.test
t.scheme "ned-adv360"

local function state()
  return t.ext("clip", "state")
end

local function normal(text)
  t.lua [[ ned.modal.enter("modeless") ]]
  t.keys "C-x h DEL"
  t.lua(string.format("ned.buffer.current():insert(%q)", text))
  t.lua [[ ned.modal.enter("normal") ]]
  t.keys "ESC +"
end

local function at(head, mark, what)
  local s = state()
  t.eq(s.head, head, what .. ": point")
  t.eq(s.mark, mark, what .. ": mark")
end

normal "abcd\nefgh\nijkl"
t.keys "v"
t.expect_echo "Mark set (rectangle mode)"
local s = state()
t.ok(s.rect and s.active, "v makes an active block")
t.keys "a a t"
s = state()
t.ok(s.count == 3 and not s.rect and not s.active, "t leaves a cursor per line")
t.type "XY"
t.keys "ESC"
t.expect_text("scratch", "XYabcd\nXYefgh\nXYijkl")
t.expect_screen "inserted"

normal "abcdef\nab\nghijkl\n"
t.keys "i i i v a a t"
t.type "-"
t.keys "ESC"
t.expect_text("scratch", "abc-def\nab -\nghi-jkl\n")

normal "abcdef\nghijkl\nmnopqr\n"
t.keys "i v a a i i i w"
t.expect_text("scratch", "aef\ngkl\nmqr\n")
t.eq(state().ring[1], "bcd\nhij\nnop", "the kill ring holds the block")
t.keys "- C-x r y"
t.expect_text("scratch", "aef\ngkl\nmqr\nbcd\nhij\nnop")

normal "abcdef\nghijkl\nmnopqr\n"
t.keys "i v a a i i i"
at(18, 1, "the rectangle")
for _, corner in ipairs { { 1, 18 }, { 15, 4 }, { 4, 15 }, { 18, 1 } } do
  t.keys "C-x C-x"
  at(corner[1], corner[2], "C-x C-x")
  t.ok(state().active and state().rect, "the rectangle stays")
end
t.keys "r"
at(1, 18, "r")

t.keys "v"
t.expect_echo "Rectangle-Mark mode disabled in current buffer"
t.ok(state().active and not state().rect, "a plain region")
t.keys "v"
t.expect_echo "Rectangle-Mark mode enabled in current buffer"
t.keys "ESC"
t.ok(not state().active and not state().rect, "the rectangle ended with the region")
t.keys "r r"
at(1, 18, "a plain exchange twice")

for i, case in ipairs {
  { "s", "abXc\nq X\ndeXf\n" },
  { "m s (", "ab(1)c\nq\nde(2)f\n" },
  { "M-x edit.wrap_pair RET (", "ab(1)c\nq\nde(2)f\n" },
} do
  local name = ("block%d.txt"):format(i)
  t.open(t.file(name, "ab1c\nq\nde2f\n"))
  t.keys("i i v a a i " .. case[1])
  t.settle()
  if case[1] == "s" then
    t.eq(state().count, 3, "one insertion on every row")
    t.type "X"
    t.keys "ESC"
  end
  t.eq(t.buffer(name), case[2], case[1])
  if case[1] ~= "s" then
    t.eq(state().count, 2, "only the wrapped rows keep cursors")
    t.ok(t.lua("return ned.view.current():selections()[2].primary"), "the last row still leads")
    t.keys(case[1] == "m s (" and "s" or "t")
    t.type "X"
    t.keys "ESC"
    local expected = case[1] == "m s (" and "abXc\nq\ndeXf\n" or "ab(X1)c\nq\nde(X2)f\n"
    t.eq(t.buffer(name), expected, "the next edit leaves the short row alone")
  end
end

local original = "ab1c\nq\nde2f\nhi\njk\n"
t.open(t.file("two-blocks.txt", original))
t.lua [[
  ned.view.current():set_selections({ {head=2, mark=10}, {head=12, mark=16} }, {region="active", primary=2})
]]
t.keys "v s"
t.settle()
t.eq(state().count, 5, "one insertion point on every row of both blocks")
t.expect_text("two-blocks.txt", "abc\nq\ndef\ni\nk\n")
t.type "X"
t.keys "ESC"
t.expect_text("two-blocks.txt", "abXc\nq X\ndeXf\nXi\nXk\n")
t.keys "C-_ C-_"
t.expect_text("two-blocks.txt", original)

t.open(t.file("empty-block.txt", "ab1c\nq\nde2f\n"))
t.keys "i i v a a m s ("
t.eq(state().count, 3, "every row gets a pair at zero width")
t.expect_text("empty-block.txt", "ab()1c\nq()\nde()2f\n")

t.open(t.file("corner.txt", "abc\nde\n"))
t.keys "i i i v a m s ("
t.expect_text("corner.txt", "ab(c)\nde\n")
t.eq(state().count, 1, "the short row at the left corner is skipped")
at(2, 5, "the remaining row leads")

t.scheme "emacs"
t.lua [[ ned.opt.editing.auto_pairs = true ]]
t.open(t.file("pairs.py", "ab1c\nq\nde2f\n"))
t.keys "C-f C-f C-x SPC C-n C-n C-f ("
t.type "X"
t.expect_text("pairs.py", "ab(X1)c\nq\nde(X2)f\n")
