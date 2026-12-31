-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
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
