-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip

-- Normal-state edits respect the active region and preserve marks across line operations.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set_many("normal", {
    h = "move.left", i = "move.right", a = "move.down", e = "move.up",
    c = "move.word_forward", d = "move.word_backward", o = "move.visual_line_end",
    n = "mark.set", r = "mark.exchange", ["{"] = "mark.pop",
    k = "select.line", p = "select.word", ["/"] = "select.paragraph",
    w = "edit.kill_region_or_line", l = "clipboard.copy", u = "clipboard.paste",
    t = "modal.insert", s = "modal.insert_replace",
    H = "edit.join_previous", I = "edit.join_next",
    ["+"] = "move.buffer_start", ["-"] = "move.buffer_end",
    ["ESC"] = "keyboard.quit_dwim",
  })
  ned.keymap.set("global", "C-,", "edit.duplicate")
  ned.keymap.set("global", "M-a", "edit.move_lines_down")
  ned.keymap.set("global", "M-e", "edit.move_lines_up")
  ned.keymap.set("normal", "<backspace>", "edit.delete_backward_dwim")
]]

local function state()
  return t.ext("clip", "state")
end

local function region()
  local s = state()
  return string.format("%d %s %s", s.head, tostring(s.mark), tostring(s.active))
end

local function normal(text)
  t.lua [[ ned.modal.enter("modeless") ]]
  t.keys "C-x h DEL"
  -- Typing newlines would indent the text and strip trailing blanks.
  t.lua(string.format("ned.buffer.current():insert(%q)", text))
  t.lua [[ ned.modal.enter("normal") ]]
  t.keys "+"
end

t.type "hello"
t.lua [[ ned.modal.enter("normal") ]]
t.keys "l"
t.expect_echo "The mark is not set now, so there is no region"

normal "aaa\nbbb\nccc\n\nddd\neee"
t.keys "a k"
t.eq(region(), "4 7 true", "`k` gives `bbb`")
t.keys "k"
t.eq(state().mark, 11, "`k k` gives `bbb\\nccc`")
t.keys "k"
t.eq(state().mark, 13, "`k k k` takes the empty line too")
t.keys "k"
t.eq(state().mark, 16, "`k k k k` ends after `ddd`, not `eee`")
t.keys "ESC a a k"
t.eq(region(), "12 13 true", "on the empty line `k` gives its line break")
t.keys "ESC + a n k"
t.eq(region(), "4 7 true", "an empty region: `k` marks `bbb`")

normal "one two three"
t.keys "n"
t.expect_echo "Mark set"
t.keys "n"
t.expect_echo "Mark deactivated"
t.eq(state().active, false)
t.keys "n"
t.expect_echo "Mark activated"

t.keys "ESC + p"
t.eq(region(), "0 3 true", "`p` marks `one`")
t.keys "p"
t.eq(state().mark, 7, "`p p` marks `one two`")

normal "hello world"
t.keys "n c l"
t.eq(state().ring[1], "hello")
t.eq(region(), "5 0 false", "a copy deactivates")

normal "hello world"
t.keys "c t"
t.eq(t.lua "return ned.modal.current()", "insert")
t.type "abc"
t.keys "ESC"
t.eq(t.lua "return ned.modal.current()", "normal")
t.eq(state().text, "helloabc world")
t.eq(region(), "8 5 false")
t.keys "r"
t.eq(region(), "5 8 true", "`r` selects the inserted text")
t.keys "l"
t.eq(state().ring[1], "abc")

normal "hello world"
t.keys "n c s"
t.type "X"
t.keys "ESC"
t.eq(state().text, "X world")
t.eq(state().ring[1], "hello", "`s` kills the region")
t.keys "+ s"
t.type "Y"
t.keys "ESC"
t.eq(state().text, "Y world")
t.eq(state().ring[1], "hello", "the deleted character is not saved")
t.keys "- s ESC"
t.eq(state().text, "Y world")

normal "abc def"
t.lua [[ ned.view.current():set_selections({ { mark = 0, head = 3 }, 4 }, { region = "active" }) ]]
t.keys "s ESC"
t.eq(state().text, " ef")
t.eq(t.lua [[ local text, parts = ned.kill.get(); return text .. " " .. #(parts or { text }) ]], "abc 1",
  "the region alone is killed")

normal "abcdef"
t.keys "i i n i i t"
t.eq(region(), "4 2 false")
t.keys "ESC"

normal "one two\nthree  \nfour"
t.keys "n c w"
t.eq(state().text, " two\nthree  \nfour")
t.eq(state().ring[1], "one")
t.keys "a c w"
t.eq(state().text, " two\nthreefour", "only blanks are left: the line break goes too")
t.eq(state().ring[1], "  \n", "the blanks and the line break")

normal "keep this"
t.keys "n c l"
t.eq(state().ring[1], "keep")
t.keys "i n c u"
t.eq(state().text, "keep keep", "the yank replaced `this`")
local kills = #state().ring
t.keys "+ n c <backspace>"
t.eq(state().text, " keep", "`<backspace>` deleted the region")
t.eq(#state().ring, kills, "and saved nothing")
t.keys "+ t C-SPC C-f C-f"
t.type "XY"
t.eq(state().text, "XYeep", "typed text replaces the region")
t.keys "C-SPC C-b RET ESC"
t.eq(state().text, "X\neep", "a line break replaces the region (the electric `RET` too)")
t.keys "+ t C-SPC C-f C-u 2 RET ESC"
t.eq(state().text, "\n\n\neep", "a count of line breaks, also replacing the region")

normal "a\n   b\nc\nd\ne"
t.keys "a H"
t.eq(state().text, "a b\nc\nd\ne")
t.eq(state().head, 1, "point at the join")
t.keys "I"
t.eq(state().text, "a b c\nd\ne")
t.keys "a n a H"
t.eq(state().text, "a b c\nd e")

normal "one\ntwo"
t.keys "i C-,"
t.eq(state().text, "one\none\ntwo")
t.eq(state().head, 5, "the copy, same column")
t.keys "n a C-,"
t.eq(state().text, "one\none\ntwo\none\ntwo\n")
t.eq(region(), "20 12 true", "the copy is selected")
normal "aaa\nbbb\nccc"
t.keys "a k C-,"
t.eq(state().text, "aaa\nbbb\nbbb\nccc")
t.eq(region(), "12 8 true", "the whole last copy, point at its end")
normal "abc"
t.keys "- C-u 0 C-,"
t.eq(state().text, "abc")
t.eq(state().head, 3, "nothing moves")

normal "aa\nbb\ncc"
t.keys "i M-a"
t.eq(state().text, "bb\naa\ncc")
t.eq(state().head, 4, "the line moved, the column kept")
t.keys "M-e M-e"
t.eq(state().text, "aa\nbb\ncc")
t.eq(t.echo(), nil, "the first line stays where it is")
normal "aa\nbb\n"
t.keys "- M-e"
t.eq(state().text, "aa\n\nbb\n")
t.eq(state().head, 3, "the empty line went up")

normal "one two"
t.keys "i i i i ESC C-x h"
t.eq(region(), "0 7 true")
t.keys "C-u C-SPC C-u C-SPC"
t.eq(state().head, 4, "back where point was")

-- Lines over 64 KiB take the CPU pool path.
t.lua [[ ned.modal.enter("modeless") ]]
t.keys "C-x h C-w"
t.lua [[ ned.buffer.current():insert(0, string.rep("abcdefghij\n", 8000) .. "end") ]]
t.keys "C-x h C-,"
local big = state()
t.eq(#big.text, 176008, "the lines and their copy, each ending with a break")
t.eq(big.text:sub(88001, 88014), "end\nabcdefghij", "the copy follows the lines")
t.eq(big.text:sub(-4), "end\n")
t.eq(string.format("%d %d", big.head, big.mark), "176008 88004", "the copy is selected")
t.keys "M-e"
local moved = state()
t.eq(#moved.text, 176008)
t.eq(moved.text:sub(-8), "end\nend\n", "the copy went above the last line")
t.eq(string.format("%d %d", moved.head, moved.mark), "176004 88000", "and the region with it")

t.scheme "emacs"
for i, keys in ipairs { "DEL", "<delete>" } do
  for j, case in ipairs {
    { "C-SPC M-f ", " two" },
    { "C-e C-SPC M-b ", "one " },
    { "C-x h ", "" },
  } do
    local name = ("delete%d%d.txt"):format(i, j)
    t.open(t.file(name, "one two"))
    t.keys(case[1] .. keys)
    t.eq(t.buffer(name), case[2], case[1] .. keys)
  end
end

for i, case in ipairs {
  { "C-e DEL", "one tw" },
  { "C-e C-SPC DEL", "one tw" },
  { "C-SPC M-f C-g DEL", "on two" },
  { "C-SPC M-f <backspace>", " two" },
  { "<delete>", "ne two" },
} do
  local name = ("mark%d.txt"):format(i)
  t.open(t.file(name, "one two"))
  t.keys(case[1])
  t.eq(t.buffer(name), case[2], case[1])
end

for i, case in ipairs {
  { "C-u 0 C-d", "one two", "previous" },
  { "C-u 0 DEL", "one two", "previous" },
  { "C-u 2 C-d", "onewo", " t" },
  { "C-u 2 DEL", "o two", "ne" },
  { "M-- C-d", "on two", "e" },
  { "M-- DEL", "onetwo", " " },
} do
  local name = ("count%d.txt"):format(i)
  t.open(t.file(name, "one two"))
  t.lua [[ ned.kill.new("previous") ]]
  t.keys("C-SPC M-f " .. case[1])
  t.eq(t.buffer(name), case[2], case[1])
  t.eq(state().ring[1], case[3], "only the counted characters reach the ring")
end

t.open(t.file("count-block.txt", "abc\ndef"))
t.keys "C-f C-x SPC C-n C-f C-u 0 DEL"
t.expect_text("count-block.txt", "abc\ndef")
t.ok(state().rect and state().active, "zero preserves the rectangle")
t.keys "C-u 1 C-d"
t.expect_text("count-block.txt", "abc\nde")
t.eq(state().ring[1], "f")

local tabs = "a12340\na\t99\na12340\n"
t.open(t.file("tab-block.txt", tabs))
t.keys "C-f C-x SPC C-n C-n C-f X"
t.expect_text("tab-block.txt", "aX2340\naX  99\naX2340\n")
t.keys "C-/"
t.expect_text("tab-block.txt", tabs, "one undo restores the tab")

t.open(t.file("guarded-block.txt", tabs))
t.lua [[ ned.buffer.current():set_span(0, 1, {read_only=true}) ]]
t.keys "C-f C-x SPC C-n C-n C-f X"
t.expect_text("guarded-block.txt", "a12340\naX  99\naX2340\n", "a rejected insertion restores its row")
t.keys "C-/"
t.expect_text("guarded-block.txt", tabs)

t.open(t.file("split.txt", "ab34\n\t99\nab34\n"))
t.keys "C-f C-x SPC C-n C-n C-f X"
t.expect_text("split.txt", "aX34\n X  99\naX34\n", "both edges fall inside the same tab")

for i, case in ipairs {
  { tabs, "aX2340\naX  99\naX2340\n", 9, 16 },
  { "ab34\n\t99\nab34\n", "aX34\n X  99\naX34\n", 7, 14 },
} do
  local name = ("tab-yank%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua [[ ned.kill.new("X") ]]
  t.keys "C-f C-x SPC C-n C-n C-f C-y"
  t.settle()
  t.expect_text(name, case[2], "yank keeps the unselected columns of a tab")
  t.eq(t.lua("return ned.view.current():selections()[2].head"), case[3], "point follows the inserted text")
  t.eq(t.lua("return ned.view.current():selections()[2].mark"), case[3] - 1, "mark excludes the padding")
  t.eq(state().head, case[4], "the last row still leads")
  t.keys "C-/"
  t.expect_text(name, case[1], "one undo restores the tab")
end

t.lua [[
  ned.keymap.set("global", "<f11>", "edit.kill_line_above")
  ned.keymap.set("global", "<f12>", "edit.kill_whole_line")
]]
local six = "one\ntwo\nthree\nfour\nfive\nsix\n"
for i, case in ipairs {
  { six, "{mark=0,head=8}", "M-x edit.join_previous RET", "one two\nthree\nfour\nfive\nsix\n" },
  { six, "{mark=4,head=0}", "M-x edit.join_previous RET", six },
  { six, "{mark=0,head=6}", "M-x edit.join_previous RET", "one two\nthree\nfour\nfive\nsix\n" },
  { six, "4", "M-x edit.join_previous RET", "one two\nthree\nfour\nfive\nsix\n" },
  { six, "8,10", "M-x edit.join_previous RET", "one\ntwo three\nfour\nfive\nsix\n" },
  { six, "4,6", "M-x edit.join_next RET", "one\ntwo three\nfour\nfive\nsix\n" },
  { six, "4,6", "C-u M-x edit.join_previous RET", "one\ntwo three\nfour\nfive\nsix\n" },
  { six, "4,8,10", "M-x edit.join_previous RET", "one two three\nfour\nfive\nsix\n" },
  { six, "8,10", "M-x edit.kill_line_above RET", "one\nthree\nfour\nfive\nsix\n" },
  { "one\na\nlong line\n", "11,14", "M-x edit.kill_line_above RET", "one\nlong line\n" },
  { six, "8,10", "C-u - 1 M-x edit.kill_whole_line RET", "one\ntwo\nfour\nfive\nsix\n" },
  { six, "8,10", "C-u - 1 M-x edit.kill_whole_line RET C-y" },
  { six, "4,8", "C-u 2 M-x edit.kill_whole_line RET", "one\nfive\nsix\n" },
  { six, "4,8", "C-u 2 M-x edit.kill_whole_line RET C-y" },
  { "ab\r\ncd\r\nef", "0,3", "C-u 0 <f12> C-y" },
  { "ab\r\n\r\ncd", "0,4,5", "C-u 0 <f12> C-y" },
  { "ab\r\ncd\r\nef", "3,7", "C-u - 1 <f12> C-y" },
  -- C-k follows the visual-line remap, while M-x uses the logical line.
  { "ab\r\ncd\r\nef", "3,7", "C-k", "abcdef" },
  { "ab\r\ncd\r\nef", "3,7", "C-k C-y" },
  { "ab\r\ncd\r\nef", "3,7", "M-x edit.kill_line RET", "abcdef" },
  { "ab\r\ncd\r\nef", "3,7", "C-u 1 C-k", "abcdef" },
  { "ab\r\ncd\r\nef", "3,7", "M-d", "ab" },
  { "ab\r\ncd\r\nef", "3,7", "M-DEL", "ef" },
  { "ab\r\ncd\r\nef", "3,7", "C-M-k", "ab" },
  { "ab\r\ncd\r\nef", "3,7", "C-u - C-M-k", "ef" },
  { "ab\r\ncd\r\nef", "3,7", "C-u 1 C-d", "abcdef" },
  { "ab\r\ncd\r\nef", "3,7", "C-u 1 DEL", "abcdef" },
  { "ab\r\ncd\r\nef", "3,7", "M-z d", "ab\r\nef" },
  { "ab\r\ncd\r\nef", "3,7", "M-SPC", "ab \r\ncd \r\nef" },
  { "ab  \r\ncd  \r\nef", "5,11", "M-\\", "ab\r\ncd\r\nef" },
  { "ab\r\ncd\r\nef", "0,3", "C-u 0 C-k C-y" },
  { "abcd\r\nef\r\n", "1,3", "C-k", "a\r\nef\r\n" },
  { "abcd\r\nef\r\n", "1,3", "C-u 1 C-k", "aef\r\n" },
  { "abcd\r\nef\r\n", "1,3", "C-k C-y" },
  -- Keep buffer order even when the first kill merges every cursor.
  { "abcdef\nxyz", "1,4", "C-k <f12> C-y" },
  { "abcdef\nxyz", "1,4", "C-k C-k <f12> C-y" },
  { "abcdef\nxyz", "1,4,8", "C-k <f12> C-y" },
  { "aa bb cc\n", "0,3,6", "M-d <f12> C-y" },
  { "aa bb cc\n", "1,4", "M-d <f12> C-y" },
  { "aa bb\ncc dd\n", "3,9", "M-d C-u 0 <f12> C-y" },
  { "aa bb\ncc dd\n", "3,9,12", "C-k <f12> C-y" },
  { "aa bb\ncc dd\n", "3,9,12", "C-k C-u 0 <f12> C-y" },
  { "aa bb cc\n", "2,5", "M-DEL C-u - <f12> C-y" },
  { "aa bb cc\n", "2,5", "M-DEL <f12> C-y" },
  { "aa bb cc\n", "1,4", "C-u 1 C-d <f12> C-y" },
  { "aa bb cc\n", "2,5", "C-u 1 DEL <f12> C-y" },
  { "abcdef", "0", "C-u 1 C-d C-d C-u 1 C-d C-y", "cdef" },
  { "aa\nbb\ncc\ndd\nee\nff\n", "7,16", "<f11> <f11> C-y", "bb\naa\ncc\nee\ndd\nff\n" },
  { "keep delete end", "7,11", "M-DEL", "keep  end" },
  { "keep delete end", "10,11", "C-u 3 DEL", "keep de end" },
  { "keep delete end", "10,11", "C-u 3 DEL C-y" },
  { "keep delete end", "5,7", "M-d C-y" },
  { "keep ABCD 12.", "4,5", "M-d", "keep 12." },
  { "keep ABCD 12.", "2,4", "C-u 3 C-d", "keCD 12." },
  { "keep ABCD 12.", "2,4", "C-u 3 C-d C-y" },
  { "A猫👀bcé!", "4,8,9", "C-u 2 C-d", "A猫!" },
  { "A猫👀bcé!", "4,8,9", "C-u 2 C-d C-y" },
  { "A猫👀bcé!", "4,8,9", "C-u 2 C-d C-/" },
  { six, "0,4,8", "M-x edit.move_lines_down RET", "four\none\ntwo\nthree\nfive\nsix\n" },
  { six, "4,8,14", "M-x edit.move_lines_up RET", "two\nthree\nfour\none\nfive\nsix\n" },
  { six, "0", "C-u 2 M-x edit.move_lines_down RET", "two\nthree\none\nfour\nfive\nsix\n" },
  { "aa\nbb\n", "0,6", "M-x edit.move_lines_up RET", "aa\n\nbb\n" },
  { "aa\nbb\ncc\nend\n", "0,3,6", "C-k C-k C-y" },
  { "one\ntwo\n", "0,4,8", "C-k C-y" },
  { "one\ntwo", "0,4", "C-k C-k C-y" },
  { "start\nred\nblue\ngreen\n", "9,14,20", "M-DEL M-DEL C-y" },
  { "début\r\nred\r\nblue\r\ngreen\r\n", "11,17,24", "M-DEL M-DEL C-y" },
  { "one two three four", "3,7", "M-d C-y" },
  { "**bold**", "{mark=0,head=1},{mark=1,head=2},{mark=6,head=7},{mark=7,head=8}", "C-w C-y" },
  { "aa x\nbb x\n", "0,5", "M-d C-y" },
} do
  local name = ("lines%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  local active = case[2]:find("mark") and ', {region="active"}' or ""
  t.lua(("ned.view.current():set_selections({%s}%s)"):format(case[2], active))
  t.keys(case[3])
  t.settle()
  t.eq(t.buffer(name), case[4] or case[1], case[3])
end

t.open(t.file("switched.txt", "a b\nc"))
t.lua [[ ned.view.current():set_selections({0,5}) ]]
t.keys "C-k C-u 1 DEL"
t.eq(state().ring[1], "c", "only the second cursor killed this time")
t.eq(state().ring[2], "a b", "the first cursor's kill stays separate")
t.keys "C-y"
t.settle()
t.expect_text("switched.txt", "\nc", "paste only at the cursor that made the latest cut")

t.open(t.file("partial.txt", "one\ntwo\n"))
t.lua [[ ned.view.current():set_selections({0,4,8}) ]]
t.keys "C-k"
t.eq(state().ring[1], "one\ntwo", "a failed cursor adds no clipboard separator")
t.lua [[ ned.view.current():set_selections({0}) ]]
t.keys "C-y"
t.settle()
t.expect_text("partial.txt", "one\ntwo\n\n")
t.keys "M-> C-k"
t.eq(state().ring[1], "one\ntwo", "failure at every cursor leaves the ring alone")

t.open(t.file("cut.txt", "word\n"))
t.lua [[ ned.kill.new("word"); ned.view.current():set_selections({0,5}) ]]
local before = #state().ring
t.keys "C-k"
t.eq(#state().ring, before, "the missed cursor does not make a duplicate entry")
t.open(t.file("elsewhere.txt", "first second\n"))
t.lua [[ ned.view.current():set_selections({{mark=0,head=5},{mark=6,head=12}}, {region="active"}) ]]
t.keys "C-y"
t.settle()
t.expect_text("elsewhere.txt", "word word\n")

t.open(t.file("moved.txt", "word\na b\n"))
t.lua [[ ned.view.current():set_selections({0,9}) ]]
t.keys "C-k"
t.lua [[ ned.view.current():set_selections({1,3}) ]]
t.keys "C-y"
t.settle()
t.expect_text("moved.txt", "\nworda wordb\n", "moving the cursors ends the cut's placement")

t.open(t.file("move-marks.txt", "aa\nbb\ncc\ndd\n"))
t.lua [[ ned.view.current():set_selections({{head=0,mark=1},{head=6,mark=7}}) ]]
t.keys "M-x edit.move_lines_down RET"
t.settle()
t.expect_text("move-marks.txt", "bb\naa\ndd\ncc\n")
t.keys "C-x C-x"
t.eq(region(), "4 3 true", "an inactive mark follows the moved line")
t.eq(t.lua("return ned.view.current():selections()[2].head"), 10)

t.open(t.file("kill-shape.txt", "a b ab"))
t.lua [[ ned.view.current():set_selections({{mark=0,head=1},{mark=2,head=3}}, {region="active"}) ]]
t.keys "M-w"
t.lua [[ ned.view.current():set_selections({{mark=4,head=5},{mark=5,head=6}}, {region="active"}) ]]
t.keys "C-w"
t.eq(state().ring[1], "ab")
t.eq(state().ring[2], "a\nb", "a fresh touching kill leaves the two-part copy intact")
t.lua [[ ned.view.current():set_selections({0, 2}) ]]
t.keys "C-y M-y"
t.expect_text("kill-shape.txt", "aa bb ")

t.open(t.file("cycle-face.txt", "abc"))
t.lua [[
  ned.kill.new("other")
  ned.face.define("test.mark", {fg="#ff0000"})
  ned.buffer.current():set_span(1, 2, {face="test.mark", field="source"})
  ned.view.current():set_selections({{mark=0, head=3}}, {region="active"})
]]
local function pasted_face()
  return t.lua [[
    local s = ned.buffer.current():span_at(1)
    return s and s.face .. ":" .. tostring(s.field)
  ]]
end
t.keys "C-w C-y"
t.eq(pasted_face(), "test.mark:nil", "paste restores the face without the field")
t.keys "M-y"
t.eq(pasted_face(), nil, "the plain entry has no face")
t.keys "M-- M-y"
t.expect_text("cycle-face.txt", "abc")
t.eq(pasted_face(), "test.mark:nil", "cycling restores the same properties as paste")
t.keys "C-/"
t.expect_text("cycle-face.txt", "other")
t.eq(pasted_face(), nil, "undo reverts the text and face together")

t.open(t.file("cycle-partial.txt", "one\ntwo\n"))
t.lua [[ ned.kill.new({"é","界","Z"}); ned.view.current():set_selections({0,4,8}) ]]
t.keys "C-k C-u C-y M-y"
t.expect_text("cycle-partial.txt", "é\n界\nZ")
t.eq(t.lua("return ned.view.current():selections()[3].head"), 7, "the skipped cursor keeps reverse orientation")
t.keys "M-- M-y"
t.expect_text("cycle-partial.txt", "one\ntwo\n", "cycling back skips the missed EOF cursor")
t.eq(state().ring[1], "one\ntwo", "the ring itself has no empty placeholder")

-- Copy three parts including an empty one. Replacing adjacent regions puts
-- two heads on the same byte until another entry fills the empty part.
for i, yank in ipairs { "C-y", "C-u C-y" } do
  local name = ("cycle-empty%d.txt"):format(i)
  t.open(t.file(name, "A C abc"))
  t.lua [[
    ned.kill.new({"é","界","Z"})
    ned.view.current():set_selections({{head=1,mark=0},{head=2,mark=2},{head=3,mark=2}}, {region="active"})
  ]]
  t.keys "M-w"
  t.lua [[
    ned.view.current():set_selections({{head=5,mark=4},{head=6,mark=5},{head=7,mark=6}},
                                      {region="active",primary=2})
  ]]
  t.keys(yank)
  t.expect_text(name, "A C AC")
  t.eq(t.lua("return #ned.view.current():selections()"), 2)
  t.keys "M-y"
  t.expect_text(name, "A C é界Z", "restore all three parts in buffer order")
  t.eq(region(), i == 1 and "9 6 false" or "6 9 false", "the middle part is still primary")
  t.keys "M-- M-y"
  t.expect_text(name, "A C AC", "cycling back merges the same two heads")
  t.keys "C-/"
  t.expect_text(name, "A C é界Z", "one undo restores the previous yank")
end
