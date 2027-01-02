-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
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

-- The second block extends left from the shared row. Its columns
-- precede the first block's there even though its corner comes later.
local source = "ABCD\nefgh\nIJKL"
for i, case in ipairs {
  { "{head=4,mark=7},{head=7,mark=10}", "CD\nef\ngh\nIJ", "AB\n\nKL", 4 },
  { "{head=4,mark=6},{head=7,mark=10}", "BCD\nefgh\nIJ", "A\n\nKL", 3 },
} do
  local name = ("row-order%d.txt"):format(i)
  t.open(t.file(name, source))
  local function blocks()
    t.lua(('ned.view.current():set_selections({%s}, {region="active", primary=2})'):format(case[1]))
    t.keys "C-x SPC"
  end
  for _, key in ipairs { "M-w", "C-w" } do
    blocks()
    t.keys(key)
    t.settle()
    t.eq(state().ring[1], case[2], "parts follow the paste destinations")
    if key == "C-w" then
      t.expect_text(name, case[3])
      t.keys "C-_"
      t.expect_text(name, source, "undo the cut before pasting")
    end
    blocks()
    t.keys "C-y"
    t.settle()
    t.expect_text(name, source, "the shared row round-trips")
    t.eq(state().count, case[4], "touching columns stay separate and overlapping columns merge")
  end
end

t.lua [[ ned.opt.editing.auto_pairs = true ]]

-- Undo restores the corners even when no row needs padding before typing.
for i, case in ipairs {
  { "X", "ABX\nXX\nXKL", 5 },
  { "(", "AB(CD)\n(ef)(gh)\n(IJ)KL", 8 },
} do
  local name = ("undo-blocks%d.py"):format(i)
  t.open(t.file(name, source))
  t.lua [[
    ned.view.current():set_selections({{head=4,mark=7},{head=7,mark=10}}, {region="active",primary=2})
  ]]
  t.keys "C-x SPC"
  t.type(case[1])
  t.expect_text(name, case[2])
  t.keys "M-x undo.buffer RET"
  t.settle()
  t.expect_text(name, source)
  local restored = state()
  t.ok(restored.active and restored.rect, "undo restores rectangle mode")
  t.eq(restored.count, 2)
  at(7, 10, "the primary block")
  local first = t.lua "return ned.view.current():selections()[1]"
  t.eq(first.head, 4)
  t.eq(first.mark, 7)
  t.keys "M-x undo.redo_buffer RET"
  t.settle()
  t.expect_text(name, case[2])
  t.eq(state().count, 4)
  t.eq(state().head, case[3], "redo restores the primary row")
end

t.open(t.file("pairs.py", "ab1c\nq\nde2f\n"))
t.keys "C-f C-f C-x SPC C-n C-n C-f ("
t.type "X"
t.expect_text("pairs.py", "ab(X1)c\nq\nde(X2)f\n")

-- Rectangle corners can project to disjoint, touching or overlapping spans on the shared row.
local shared = "abcde\nabcde\nabcde\n"
for i, case in ipairs {
  { "{head=0,mark=7},{head=9,mark=16}", "(", "(a)bcde\n(a)bc(d)e\nabc(d)e\n", 4, 14 },
  { "{head=1,mark=6},{head=13,mark=8}", "(", "(a)bcde\n(a)(b)cde\na(b)cde\n", 4, 20 },
  { "{head=4,mark=6},{head=7,mark=16}", '"', '"abcd"e\n"abcd"e\na"bcd"e\n', 3, 9 },
} do
  local name = ("shared-pairs%d.py"):format(i)
  t.open(t.file(name, shared))
  t.lua(('ned.view.current():set_selections({%s}, {region="active", primary=2})'):format(case[1]))
  t.keys "C-x SPC"
  t.type(case[2])
  t.expect_text(name, case[3])
  t.eq(state().count, case[4], "one cursor per wrapped span")
  t.eq(state().head, case[5], "the primary keeps its direction")
  t.keys "C-_"
  t.expect_text(name, shared)
end

t.open(t.file("mixed-wrap.txt", original))
t.lua [[
  ned.view.current():set_selections({ {head=2, mark=10}, {head=13, mark=16} }, {region="active", primary=2})
]]
t.keys "C-x SPC M-x edit.wrap_pair RET ("
t.settle()
t.expect_text("mixed-wrap.txt", "ab(1)c\nq\nde(2)f\nh()i\nj()k\n")
t.eq(state().count, 4, "skip the short row and wrap both zero-width rows")
t.ok(t.lua "return ned.view.current():selections()[3].primary", "the zero-width block still leads")
