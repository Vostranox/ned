-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip

local t = ned.test
t.scheme "emacs"
local keys, lua = t.keys, t.lua
local function state()
  return t.ext("clip", "state")
end

local serial = 0
local function select_at(positions, active)
  lua(('ned.view.current():set_selections({%s}, {region="%s"})'):format(
    positions, active and "active" or "inactive"))
end
local function open(text, positions, ext, active)
  serial = serial + 1
  t.open(t.file("edit" .. serial .. "." .. (ext or "txt"), text))
  select_at(positions or "0", active)
end
local function run(cmd)
  keys("M-x " .. cmd .. " RET")
  t.settle()
end

-- Regions ending at the same head unite before duplicate cursors disappear.
for primary = 1, 2 do
  open("abcdef")
  lua(([[
    ned.view.current():set_selections({{mark=1,head=3},{mark=5,head=3}},
      {region="active",primary=%d})
  ]]):format(primary))
  local merged = lua "return ned.view.current():selections()"
  t.eq(#merged, 1)
  t.eq(merged[1].head, primary == 1 and 5 or 1)
  t.eq(merged[1].mark, primary == 1 and 1 or 5)
  keys "x"
  t.eq(state().text, "axf")
end

open("")
keys "C-u 5 <f3> <f3> SPC <f4> <f4>"
t.eq(state().text, "5 6 ", "replay advances the counter")
keys "<f3> C-g <f4>"
t.eq(state().text, "5 6 7 ", "cancelling a recording restores its predecessor's counter")

open("")
keys "<f3> A <f4> C-x C-k n saved RET C-x C-k b <f8>"
keys "<f3> B <f4> C-x C-k b saved RET C-g <f8>"
t.eq(state().text, "ABA", "cancelling a binding preserves the old macro")
keys "M-x macro.bind RET save RET"
t.settle()
t.expect_echo_match "macro%.save.*already defined"
lua [[ ned.keymap.set("global", "C-x C-k", "move.right") ]]
keys "M-x macro.bind RET saved RET 1"
t.settle()
t.expect_echo_match "bound to a command"
keys "<f8>"
t.settle()
t.eq(state().text, "ABAA", "a rejected key leaves the old recording bound")
keys "M-x macro.bind RET fresh RET 1"
t.settle()
t.expect_echo_match "bound to a command"
t.eq(lua [[ return ned.command.describe("macro.fresh") ~= nil ]], false, "no failed binding was published")

open("one")
keys "A <right> B <right> C"
local edited = state().text
keys "C-u 2 C-_ C-u 3 C-?"
t.eq(state().text, edited, "counted redo stops at the last undone edit")

open("8-1\r\n8-1", "2,7")
run("edit.increment_number")
t.eq(state().text, "8-2\r\n8-2", "binary minus")

open(string.rep("9", 41))
run("edit.increment_number")
t.eq(state().text, "1" .. string.rep("0", 41), "decimal carry beyond i128")

open("one", "{head=0,mark=2}")
lua [[
  ned.kill.new("safe")
  ned.spawn(function()
    ned.command.run("clipboard.copy", {""})
    ned.command.run("edit.kill_region", {42})
  end)
]]
t.settle()
t.eq(state().text, "one", "an invalid flag cannot cut an inactive mark")
t.eq(t.ext("clip", "clipboard"), "safe", "an invalid flag cannot replace the clipboard")

local data = "foo = 1\r\nbar = 2\r\n"
open(data, "1", "toml")
keys "M-q"
t.eq(state().text, data, "TOML assignments")

local doc = "---\r\ntitle: Test\r\n---\r\nHeading\r\n=======\r\nBody   text"
open(doc, tostring(#doc - 1), "md")
keys "M-q"
t.eq(state().text, (doc:gsub("Body   text", "Body text")), "front matter and Setext")

local block = "* Title\r\n#+begin_src js\r\n  let x = 1;\r\n#+end_src\r\n"
open(block .. "Body   text", tostring(#block + 1), "org")
keys "M-q"
t.settle()
t.eq(state().text, block .. "Body text", "Org source block")

lua "ned.opt.ui.fill_column=12; ned.opt.editing.tab_width=4"
local script = "#!/usr/bin/env python3\r\nprint(1)"
open(script, "3", "py")
keys "M-q"
t.eq(state().text, script, "shebang")

open("\talpha beta\r\n\r\n界界 aa 界界 aa", "1,18")
keys "M-q"
t.eq(state().text, "\talpha\r\n\tbeta\r\n\r\n界界 aa 界界\r\naa", "fill measures display cells")
lua "ned.opt.ui.fill_column=70"

open("one    two    three", "1,8,15")
keys "M-q X"
t.eq(state().text, "oXne tXwo tXhree", "each cursor follows its word")

open("XéY", "1")
keys "C-t"
t.eq(state().text, "éXY", "combining marks travel with their base")

open("abc\r\ndef\r\nghi", "{head=1,mark=7}", nil, true)
keys "C-x r M-w"
select_at("11")
keys "C-y"
t.eq(state().text, "abc\r\ndef\r\ngbhi\r\n e", "rectangle extension uses the buffer line ending")

open("foo_bar", "0", "rs")
lua 'ned.opt.case.inflection_forms={"kebab"}'
run("case.inflection_all_cycle")
t.eq(state().text, "foo_bar", "no applicable spelling")

lua "ned.opt.editing.auto_pairs=true"
open("a\r\n()", "1,4")
keys "<backspace>"
t.eq(state().text, "\r\n", "pair at the secondary cursor")
lua "ned.opt.editing.auto_pairs=false"

open("x     y", "1,3")
keys "M-SPC M-SPC M-SPC"
t.eq(state().text, "x     y", "two cursors in the same whitespace")

open("abc")
lua [[
  ned.opt.editing.collapse_selection=true
  ned.opt.editing.select_on_move=true
  ned.opt.editing.select_on_move_commands={"move.right"}
]]
keys "<right> X"
t.eq(state().text, "Xbc", "a movement selection survives the motion that starts it")
lua "ned.opt.editing.select_on_move=false; ned.opt.editing.collapse_selection=false"

open("z\r\na\r\na\r\n", "0,3")
run("edit.sort_lines_unique")
t.eq(state().text, "a\r\nz\r\n", "sort the whole buffer once")

local function move_lines(direction, count)
  lua(([[
    ned.spawn(function()
      ned.command.run("edit.move_lines_%s", {}, { prefix = %s })
    end)
  ]]):format(direction, count))
  t.settle()
  return lua "return ned.view.current():selections()"
end

-- The count is the number of unselected lines to pass, even when two
-- blocks cross some of the same lines or run out of room at the edge.
local five = "a\nb\nc\nd\ne\n"
for _, case in ipairs {
  { five, "0,2", "down", 2, "c\nd\na\nb\ne\n", {4,6} },
  { five, "0,4", "down", 2, "b\nd\na\ne\nc\n", {4,8} },
  { five, "4,8", "up", 2, "c\na\ne\nb\nd\n", {0,4} },
  { five, "4,8", "down", -2, "c\na\ne\nb\nd\n", {0,4} },
  { five, "0,4", "down", "math.maxinteger", "b\nd\ne\na\nc\n", {6,8} },
  { five, "4,8", "down", "math.mininteger", "c\ne\na\nb\nd\n", {0,2} },
  { five, "0,10", "down", "math.maxinteger", "b\nc\nd\ne\na\n", {8,10} },
  { five, "6,8", "down", 2, five, {6,8} },
  { five, "0,2", "up", 2, five, {0,2} },
  { five, "0,4", "down", 0, five, {0,4} },
  { "é\r\nbb\r\nc\r\ndd", "2,9", "down", 2, "bb\r\ndd\r\né\r\nc\r\n", {10,13} },
  { "a\r\nb\r\nc\r\nd", "6,9", "up", 2, "c\r\nd\r\na\r\nb\r\n", {0,3} },
} do
  open(case[1], case[2])
  local sels = move_lines(case[3], case[4])
  t.eq(state().text, case[5], case[2] .. " " .. case[3] .. " " .. case[4])
  t.eq(#sels, #case[6])
  for i, head in ipairs(case[6]) do t.eq(sels[i].head, head) end
  if case[1] ~= case[5] then
    keys "C-_"
    t.eq(state().text, case[1], "one undo restores all moved blocks")
  end
end
open(five, "{mark=0,head=4},{mark=6,head=8}", nil, true)
local moved = move_lines("down", 2)
t.eq(state().text, "c\ne\na\nb\nd\n", "move selected lines together")
t.eq(moved[1].mark, 4)
t.eq(moved[1].head, 8, "an endpoint at the following line start travels with the region")
t.eq(moved[2].mark, 8)
t.eq(moved[2].head, 10)
open(five, "{head=0,mark=4},{head=4,mark=0}")
moved = move_lines("down", 2)
t.eq(moved[1].mark, 8, "an inactive mark follows the other block")
t.eq(moved[2].mark, 4)

local groups = "ab\r\ncd\r\nef\r\ngh\r\n"
open(groups, "{head=0,mark=5},{head=8,mark=13}", nil, true)
keys "C-x r M-w"
t.eq(lua("return ned.kill.get(0)"), "a\nc\ne\ng", "rectangle copy visits both groups")
select_at("{head=0,mark=5},{head=8,mark=13}", true)
keys "C-x r t Q RET"
t.settle()
t.eq(state().text, "Qb\r\nQd\r\nQf\r\nQh\r\n", "string rectangle visits both groups")
keys "C-_"
t.eq(state().text, groups, "one undo for both rectangles")

local shared = "abcde\nabcde\nabcde\n"
local corners = "{head=0,mark=7},{head=9,mark=16}"
open(shared, corners, nil, true)
keys "C-x r M-w"
t.eq(lua("return ned.kill.get(0)"), "a\na\nd\nd", "copy two columns on the shared row")
for _, key in ipairs { "k", "d" } do
  select_at(corners, true)
  keys("C-x r " .. key)
  t.settle()
  t.eq(state().text, "bcde\nbce\nabce\n", "use both original columns")
  t.eq(lua("return ned.kill.get(0)"), "a\na\nd\nd", "kill agrees with copy")
  keys "C-_"
  t.eq(state().text, shared, "undo both blocks")
end

-- The first rectangle ends inside the tab, the second starts in it.
local split_tab = "ab\n\t\nabcd"
open(split_tab, "{head=2,mark=3},{head=8,mark=4}", nil, true)
keys "C-x SPC X"
t.eq(state().text, "X\nX X\nabcX", "typing keeps the gap in a shared tab")
keys "C-_"
t.eq(state().text, split_tab, "undo restores the shared tab")

-- On the middle row the partial tab and Z both start at byte 7 after column snapping.
local adjacent = "abcde\n\tZ\nabcde\n"
local touching = "{mark=1,head=7},{mark=8,head=13}"
open(adjacent, touching, nil, true)
keys "C-x SPC X Y"
t.eq(state().text, "aXYe\n XYXY\nabcdXY\n", "adjacent tab and text keep separate cursors")
open(adjacent, touching, nil, true)
lua [[ ned.kill.new({"A", "B", "C", "D"}) ]]
keys "C-x SPC C-y"
t.eq(state().text, "aAe\n BC\nabcdD\n", "one paste part per rectangle row")
lua "ned.opt.editing.auto_pairs=true"
open(adjacent, touching, nil, true)
keys "C-x SPC C-u 2 ("
t.eq(state().text, "a((e\n ((((\nabcd((\n", "repeated delimiters replace only the selected columns")
lua "ned.opt.editing.auto_pairs=false"

for _, key in ipairs { "<backspace>", "<delete>" } do
  local short = "ab1c\nq\nde2f\nhi3k"
  open(short, "{head=2,mark=10},{head=14,mark=15}", nil, true)
  keys("C-x SPC " .. key)
  t.eq(state().text, "abc\nq\ndef\nhik", "only delete covered columns")
  open(short, "{head=2,mark=10},{head=14,mark=14}", nil, true)
  keys("C-x SPC " .. key)
  t.eq(state().text, key == "<delete>" and "abc\nq\ndef\nhik" or "abc\nq\ndef\nh3k",
       "only the zero-width block uses ordinary deletion")
  open(short, "{head=2,mark=9},{head=14,mark=14}", nil, true)
  keys("C-x SPC " .. key)
  t.eq(state().text, key == "<delete>" and "abc\nq\ndef\nhik" or "a1c\nq\nd2f\nh3k",
       "zero-width deletion skips the unreachable row")
end

open("a\r\nb", "{head=0,mark=1},{head=3,mark=4}", nil, true)
keys "C-x SPC Q"
t.eq(state().text, "Q\r\nQ", "typing replaces both blocks")

local group = "a=1\r\nbb=2\r\n"
local aligned = "a  =1\r\nbb =2\r\n"
open(group .. "\r\n" .. group, "{head=0,mark=9},{head=13,mark=22}", nil, true)
keys "M-m e a = RET"
t.settle()
t.eq(state().text, aligned .. "\r\n" .. aligned, "align each marked group")

-- With text selected elsewhere, an empty mark must not add its whole line.
local literal = 'println!("a    =b");\n'
open(literal .. "a=1\nbb=2", "{head=0,mark=0},{head=21,mark=29}", "rs", true)
keys "M-m e a = RET"
t.settle()
t.eq(state().text, literal .. "a  =1\nbb =2", "alignment leaves the literal alone")
open("a    =1", "{head=0,mark=0}", nil, true)
keys "M-m e a = RET"
t.settle()
t.eq(state().text, "a =1", "a lone empty mark still aligns its line")

open("   foo();\nfn f() {\nbar();\n}\n", "{head=0,mark=0},{head=10,mark=28}", "rs", true)
run("edit.indent_region")
t.eq(state().text, "   foo();\nfn f() {\n    bar();\n}\n", "indent only the selected lines")
select_at("{head=0,mark=0}", true)
run("edit.indent_region")
t.eq(state().text, "foo();\nfn f() {\n    bar();\n}\n", "a lone empty mark still indents its line")

-- Indentation on the next line depends on the new indentation above it.
local code = "if ready:\na()\nb()\n"
local indented = "if ready:\n    a()\n    b()\n"
for _, case in ipairs {
  { "indent_region", "{head=10,mark=12},{head=13,mark=13},{head=14,mark=17}", true },
  { "indent_region", "{head=17,mark=14},{head=13,mark=13},{head=12,mark=10}", false },
  { "indent_region", "{head=10,mark=10},{head=14,mark=14}", false },
  { "indent_for_tab", "{head=10,mark=12},{head=13,mark=13},{head=14,mark=17}", true },
  { "indent_for_tab", "10,14", false },
  { "indent_for_tab", "{head=10,mark=12},14", true },
} do
  open(code, case[2], "py", case[3])
  run("edit." .. case[1])
  t.eq(state().text, indented, case[1] .. " on adjacent lines")
  keys "C-_"
  t.eq(state().text, code, "undo both lines together")
end

open("    abc\n    xyz\n", "{head=0,mark=9},{head=11,mark=11}", nil, true)
run("edit.indent_selection")
t.eq(state().text, "        abc\n            xyz\n", "shift the selected lines and Tab at the extra cursor")
keys "C-_"
t.eq(state().text, "    abc\n    xyz\n")

open("ab\r\ncd\r\nef", "{head=0,mark=6}", "rs", true)
keys "C-x C-;"
t.eq(state().head, 14, "comment advances past the selected rows")

open("a\r\nb\r\n", "0,3")
keys "X <right> Y <left> <left> M-m e u b q"
t.settle()
t.eq(state().head, 1, "undo tree quit restores the opening cursor")
t.eq(lua("return ned.view.current():selections()[2].head"), 6, "and the secondary cursor")

open("prefix\r\n" .. ("A!\r\n"):rep(10002), "{head=0,mark=40016}", nil, true)
keys "M-x cursors.regexp_mark RET A RET"
t.settle()
t.ok(t.screen():find("10002 cursors?", 1, true), "large selection confirmation")
keys "n"
t.settle()
t.ok(state().active and state().head == 0, "declining cursors keeps the region")
t.eq(lua("return ned.view.current():selections()[1].mark"), 40016, "the far end of the region")
keys "C-g C-g"

open("aZ\r\nbZ\r\ncZ\r\n")
keys "M-x edit.zap_to_char RET Z"
select_at("2,6")
keys "C-:"
t.settle()
t.ok(t.screen():find("zap_to_char", 1, true), "repeat uses the prompted character")
keys "n"
t.settle()

open("ZpZ\nZaZ\nZbZ", "2")
keys "M-- M-z Z"
t.eq(state().text, "Z\nZaZ\nZbZ", "backward zap")
select_at("4,8")
keys "C-:"
t.settle()
t.ok(t.screen():find("-1", 1, true), "confirmation shows the backward count")
keys "y"
t.settle()
t.eq(state().text, "Z\nZ\nZ", "repeat zaps backward at both cursors")

open("XOLDY\r\nXOLDY", "{head=1,mark=4},{head=8,mark=11}", nil, true)
lua [[ned.kill.new("ABC"); ned.kill.new("NEW")]]
keys "M-y"
t.settle()
local _, previews = t.screen():gsub("XNEWY", "")
t.eq(previews, 2, "preview hides both replacements")
keys "C-g"
t.settle()
t.eq(state().text, "XOLDY\r\nXOLDY", "cancelling leaves the text alone")
select_at("{head=1,mark=4},{head=8,mark=11}", true)
keys "C-x SPC M-y"
t.settle()
local _, blocks = t.screen():gsub("XNEWY", "")
t.eq(blocks, 2, "preview includes both rectangles")
keys "RET"
t.settle()
t.eq(state().text, "XNEWY\r\nXNEWY", "paste matches the rectangle preview")

open("one two\r\nthree four\r\n", "{head=0,mark=3},{head=9,mark=19}", nil, true)
run("edit.count_words")
t.eq(t.echo():match("(%d+) word"), "3", "count every active selection")

-- Both rectangles include the first tab on the middle row. The last cursor has no width.
local tabs = "A\tB\tC\nD\tE\tF\nG\tH\tI\nJ\tK\n"
open(tabs, "{head=2,mark=7},{head=10,mark=13},{head=19,mark=19}", nil, true)
keys "C-x SPC"
run("edit.count_words")
t.eq(t.echo():match("(%d+) character"), "7", "count overlapping columns once")
run("edit.untabify")
t.eq(state().text, "A   B\tC\nD   E   F\nG   H   I\nJ\tK\n", "expand only the selected tabs")
keys "C-_"
t.eq(state().text, tabs, "one undo restores both rectangles")

local blanks = "A   \nB   \nC   \nD   \nE   \n"
local blank_columns = "{head=1,mark=9},{head=16,mark=24}"
open(blanks, blank_columns, nil, true)
keys "C-x SPC"
run("edit.tabify")
t.eq(state().text, "A\t\nB\t\nC   \nD\t\nE\t\n", "leave the gap between rectangles alone")

open(blanks, blank_columns, nil, true)
keys "C-x SPC"
run("whitespace.cleanup")
t.eq(state().text, "A\nB\nC   \nD\nE\n", "clean only the selected trailing blanks")

open(blanks, blank_columns, nil, true)
lua "ned.buffer.current():set_span(21, 24, {read_only=true})"
keys "C-x SPC"
run("whitespace.cleanup")
t.eq(state().text, blanks, "a protected row prevents partial cleanup")

-- A tab can replace the blanks before point, but must leave earlier cursors
-- in the same run at their original display columns until their own turn.
for _, case in ipairs {
  { "    x", "1,3", "indent_selection", "        x", {4,7} },
  { "界   x", "4,5", "tab_to_tab_stop", "界        x", {5,10} },
  { "\t  x", "1,2", "tab_to_tab_stop", (" "):rep(13) .. "x", {8,12} },
  { "\t   x", "2,3", "indent_for_tab", "\t\t\t x", {2,3}, "mk" },
  { "a\t  x", "3", "tab_to_tab_stop", "a        x", {8} },
} do
  open(case[1], case[2], case[6])
  run("edit." .. case[3])
  t.eq(state().text, case[4], case[3])
  local sels = lua "return ned.view.current():selections()"
  t.eq(#sels, #case[5])
  for i, head in ipairs(case[5]) do t.eq(sels[i].head, head, case[3]) end
  keys "C-_"
  t.eq(state().text, case[1], "one undo restores the original blanks")
end

open("    x", "1,3")
lua "ned.buffer.current():set_span(0, 1, {read_only=true})"
run("edit.tab_to_tab_stop")
t.eq(state().text, "     x", "only the second cursor can replace its blanks")
local tabbed = lua "return ned.view.current():selections()"
t.eq(tabbed[1].head, 1)
t.eq(tabbed[2].head, 4)
