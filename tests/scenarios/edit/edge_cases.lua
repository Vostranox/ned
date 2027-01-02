-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Extreme counts and stale prompts must leave buffers and selections intact on refusal.

local t = ned.test
t.scheme "emacs"

local function run(name, count)
  t.lua(([[
    done = nil
    ned.spawn(function()
      done, reason = pcall(ned.command.run, %q, {}, { prefix = %s })
    end)
  ]]):format(name, count or "nil"))
  t.settle()
  return t.lua "return done"
end

t.open(t.file("notes.txt", "a\r\nb\r\n"))
t.ok(run("edit.open_line_below"))
t.expect_text("notes.txt", "a\r\n\r\nb\r\n")
t.lua "ned.view.current():set_selections({0})"
t.ok(run("edit.open_line_above"))
t.expect_text("notes.txt", "\r\na\r\n\r\nb\r\n")
t.lua "ned.view.current():set_selections({4})"
t.eq(run("edit.increment_number"), false)
t.eq(t.lua "return tostring(reason):find('No number at point', 1, true) ~= nil", true)
t.lua "ned.view.current():set_selections({0})"
t.eq(run("move.group_in", "math.maxinteger"), false)
t.ok(t.lua "return tostring(reason):find('No group to enter', 1, true) ~= nil")
t.eq(t.lua "return ned.view.current():selections()[1].head", 0)
for _, command in ipairs { "move.expression_backward", "move.group_backward" } do
  t.lua "ned.view.current():set_selections({0})"
  t.ok(run(command, "math.mininteger"), command)
  t.eq(t.lua "return ned.view.current():selections()[1].head", t.lua "return ned.buffer.current():len()", command)
end

-- Opening a line can fail at one cursor while the original indentation remains writable.
for _, case in ipairs { {"above", 1, 23}, {"below", 9, 14} } do
  local name = "open-" .. case[1] .. ".py"
  local original = "x\n   foo()\nif ready:\nwork()\n"
  t.open(t.file(name, original))
  t.lua(([[
    ned.buffer.current():set_span(%d, %d, {read_only=true})
    ned.view.current():set_selections({6, %d})
  ]]):format(case[2], case[2]+1, case[3]))
  t.ok(run("edit.open_line_" .. case[1]))
  t.expect_text(name, "x\n   foo()\nif ready:\n    \nwork()\n", "only the new line is indented")
  t.eq(t.lua "return ned.view.current():selections()[1].head", 6)
  t.keys "C-/"
  t.expect_text(name, original)
end

t.open(t.file("shift.txt", " a\n b"))
t.lua [[ ned.view.current():set_selections({{head=0, mark=5}}, {region="active"}) ]]
t.eq(run("edit.indent_rigidly", "math.maxinteger"), false)
t.eq(run("edit.indent_rigidly", "34000000"), false)
t.expect_text("shift.txt", " a\n b")

t.lua [[ ned.tab.new { name = "two" }; ned.tab.new { name = "three" } ]]
t.ok(run("tab.next", "math.maxinteger"))
t.eq(t.lua "return ned.tab.current().index", 1)
t.ok(run("tab.previous", "math.mininteger"))
t.eq(t.lua "return ned.tab.current().index", 3)

for _, command in ipairs { "edit.newline", "edit.electric_newline", "edit.newline_no_comment" } do
  local name = command .. ".txt"
  t.open(t.file(name, "abc def"))
  t.lua [[ ned.view.current():set_selections({{head=2,mark=0},{head=4,mark=6}}, {region="active"}) ]]
  t.ok(run(command, 0))
  t.expect_text(name, "abc def", "zero line breaks leave both selections intact")
  t.type "x"
  t.expect_text(name, "xc xf", "both selections are still active")
end

for _, size in ipairs { 5, 70000 } do
  local name = "move" .. size
  local text = string.rep("a", size) .. "\nb\n"
  t.open(t.file(name, text))
  t.lua "ned.buffer.current():set_span(1, 2, {read_only=true})"
  t.eq(run("edit.move_lines_down"), false, "a protected line cannot move")
  t.expect_text(name, text)
  t.open(t.file("copy" .. size, text))
  t.lua(([[ ned.view.current():set_selections({{head=1,mark=%d}}) ]]):format(size+2))
  t.ok(run("edit.duplicate"))
  t.eq(t.lua "return ned.view.current():selections()[1].mark", 2*size+3)

  -- Empty active regions stay empty on the copy, including on the CPU pool.
  local name = "empty-copy" .. size
  t.open(t.file(name, text))
  t.lua [[ ned.view.current():set_selections({{head=1,mark=1}}, {region="active"}) ]]
  t.ok(run("edit.duplicate"))
  local sel = t.lua "return ned.view.current():selections()[1]"
  t.eq(sel.head, size+2)
  t.eq(sel.mark, sel.head)
end

t.open(t.file("mixed-copy.txt", "abc\ndef\n"))
t.lua [[ ned.view.current():set_selections({{head=0,mark=0},{head=4,mark=7}}, {region="active"}) ]]
t.ok(run("edit.duplicate"))
t.keys "x"
t.expect_text("mixed-copy.txt", "abc\nxabc\ndef\nx")

-- Every cursor gets a copy even when the original line needs a final break.
for i, case in ipairs {
  { "abc", "0,2", 1, "abc\nabc\nabc\n", {4,10} },
  { "abc\n", "0,2", 1, "abc\nabc\nabc\n", {4,10} },
  { "abc", "0,1,3", 2, ("abc\n"):rep(7), {8,17,27} },
  { "hi\r\nabc", "4,6", 1, "hi\r\nabc\r\nabc\r\nabc\r\n", {9,16} },
} do
  local name = ("copies-%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua(("ned.view.current():set_selections({%s})"):format(case[2]))
  t.ok(run("edit.duplicate", case[3]))
  t.expect_text(name, case[4])
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, #case[5])
  for j, head in ipairs(case[5]) do t.eq(sels[j].head, head) end
  t.keys "C-/"
  t.expect_text(name, case[1])
end

t.open(t.file("tabs.txt", "\tx\n\ty\n"))
t.lua "ned.buffer.current():set_span(3, 4, {read_only=true})"
t.eq(run("edit.untabify"), false)
t.expect_text("tabs.txt", "\tx\n\ty\n")

t.open(t.file("steps.txt", "one\ntwo"))
t.eq(run("cursors.skip_next"), false)
t.eq(t.lua "return #ned.view.current():selections()", 1)
t.ok(run("cursors.mark_next"))
t.eq(run("cursors.skip_next"), false)
t.eq(t.lua "return #ned.view.current():selections()", 2)

t.open(t.file("matches.txt", "aa"))
t.keys "C-SPC C-f"
t.ok(run("cursors.mark_next"))
t.type "x"
t.eq(t.lua "return #ned.view.current():selections()", 2, "touching matches keep both cursors")
t.type "y"
t.expect_text("matches.txt", "xyxy")

-- A scan from the left must never extend the chosen match into its neighbours.
for i, case in ipairs {
  { "aaaa aa", "{mark=1,head=3}", "aXa X" },
  { "aaaaa", "{head=1,mark=3}", "aXX" },
  { "éééé éé", "{mark=2,head=6}", "éXé X" },
} do
  local name = "match-overlap-" .. i .. ".txt"
  t.open(t.file(name, case[1]))
  t.lua("ned.view.current():set_selections({" .. case[2] .. "}, {region='active'})")
  t.ok(run("cursors.mark_all_dwim"))
  t.eq(t.lua "return #ned.view.current():selections()", 2)
  t.type "X"
  t.expect_text(name, case[3])
  t.keys "C-/"
  t.expect_text(name, case[1])
end

-- Reverse selections can wrap or meet an oppositely directed neighbour.
for i, case in ipairs {
  { "{{head=0,mark=1}}", "add_next_match", "mark_next" },
  { "{{head=1,mark=2}}", "add_next_match", "add_next_match" },
  { "{{head=0,mark=1},{head=2,mark=1}}", "mark_next" },
  { "{{head=1,mark=2},{head=3,mark=2}}", "mark_previous", primary=2 },
} do
  local name = "adjacent-" .. i .. ".txt"
  t.open(t.file(name, "aaa"))
  t.lua(("ned.view.current():set_selections(%s, {region='active',primary=%d})"):format(case[1], case.primary or 1))
  for j = 2, #case do t.ok(run("cursors." .. case[j])) end
  t.eq(t.lua "return #ned.view.current():selections()", 3)
  t.type "X"
  t.expect_text(name, "XXX")
end

-- A bare primary cursor must not hide selected text at the other cursors.
for _, cmd in ipairs { "cursors.quit", "keyboard.quit_dwim" } do
  t.open(t.file(cmd .. ".txt", "a cat"))
  t.lua [[ned.view.current():set_selections({0, {mark=2, head=5}}, {region="active"})]]
  t.ok(run(cmd))
  t.eq(t.lua "return #ned.view.current():selections()", 2, "first quit keeps the cursors")
  t.type "X"
  t.expect_text(cmd .. ".txt", "Xa catX")
  t.ok(run(cmd))
  t.eq(t.lua "return #ned.view.current():selections()", 1)
end

for _, cmd in ipairs { "cursors.mark_next", "cursors.add_next_match", "cursors.mark_all_dwim" } do
  local name = cmd .. ".txt"
  t.open(t.file(name, "a cat cat dog"))
  t.lua [[ned.view.current():set_selections({{head=0, mark=0}, {head=2, mark=5}}, {region="active"})]]
  t.ok(run(cmd))
  local all = cmd == "cursors.mark_all_dwim"
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, all and 2 or 3)
  t.eq(sels[#sels].head, 6, "match follows the selected text's direction")
  t.type "X"
  t.expect_text(name, all and "a X X dog" or "Xa X X dog")
end

-- A match that would swallow a cursor is already occupied. Keep looking.
for _, pos in ipairs { 5, 7 } do
  local name = "occupied-" .. pos .. ".txt"
  t.open(t.file(name, "cat cat cat"))
  t.lua(('ned.view.current():set_selections({{mark=0, head=3}, %d}, {region="active"})'):format(pos))
  t.ok(run("cursors.add_next_match"))
  t.eq(t.lua "return #ned.view.current():selections()", 3)
  t.type "X"
  t.expect_text(name, pos == 5 and "X cXat X" or "X catX X")
end

t.open(t.file("marks.txt", "abc\ndef"))
t.keys "C-SPC"
t.ok(run("cursors.mark_next"))
t.keys "C-SPC C-e"
t.type "X"
t.expect_text("marks.txt", "X\nX")

t.open(t.file("redo.txt", "aé"))
t.keys "C-f DEL C-x h"
t.ok(run("undo.undo"))
t.ok(run("undo.redo"))
t.type "X"
t.expect_text("redo.txt", "Xé")

t.open(t.file("comments.rs", "abc def\nnext\n"))
t.lua "ned.view.current():set_selections({0, 4})"
t.ok(run("edit.comment_line"))
t.expect_text("comments.rs", "// abc def\nnext\n")
t.lua [[ ned.view.current():set_selections({{mark=0,head=2},{mark=4,head=7}}, {region="active"}) ]]
t.ok(run("edit.comment_dwim"))
t.expect_text("comments.rs", "abc def\nnext\n")

t.open(t.file("options.jsonc", '/* "strict": true, */\n// "x": 1, /* note */'))
t.keys "C-x h"
t.ok(run("edit.comment_line"))
t.expect_text("options.jsonc", '"strict": true,\n"x": 1, /* note */')

for i, path in ipairs { "src/*.rs", "https://example.org/path" } do
  local name = "path" .. i .. ".json"
  local prefix, tail = '{"path":"', '",\n"keep":true}\n'
  local at = #prefix + path:find("/", 1, true) - 1
  t.open(t.file(name, prefix .. path .. tail))
  t.lua(("ned.view.current():set_selections({%d})"):format(at))
  t.ok(run("edit.kill_expression"))
  t.expect_text(name, (prefix .. path):sub(1, at) .. tail)
end

t.open(t.file("block.rs", "/* a long block comment that should keep its opener */\n"))
t.lua [[ ned.option.set("ui.fill_column", 12, { buffer = ned.buffer.current() }) ]]
run("edit.fill_paragraph")
t.expect_text("block.rs", "/* a long block comment that should keep its opener */\n")

t.open(t.file("word.txt", "HTTP"))
t.keys "M-u"
t.eq(t.lua "return ned.buffer.current().modified", false)
t.eq(t.lua "return ned.view.current():selections()[1].head", 4)

-- Two byte positions can address one grapheme. A deletion can also
-- expose a new CRLF that was not under either cursor.
for i, case in ipairs {
  { "Xa\u{301}Y", "2,4", "edit.delete_backward_char", "XY" },
  { "X\r\nY", "2,3", "edit.delete_backward_dwim", "XY" },
  { "Xa\u{301}Y", "0,2,4", "edit.delete_backward_char", "XY" },
  { "X\rZ\nY", "1,2", "edit.delete_char", "X\nY" },
  { "XaZ\u{301}Y", "1,{head=3,mark=2}", "edit.delete_forward_dwim", "X\u{301}Y" },
} do
  local name = ("cluster-%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua(("ned.view.current():set_selections({%s}, {region='active'})"):format(case[2]))
  t.ok(run(case[3]))
  t.expect_text(name, case[4], case[3])
  t.ok(run("undo.undo"))
  t.expect_text(name, case[1], "undo restores the original graphemes")
end

-- Byte positions between CR and LF refer to the same break. Insertions
-- precede it and either deletion direction takes the entire break.
local line_ends = "ab\r\ncd\r\nef"
local split = "ab\r\n\r\ncd\r\n\r\nef"
t.open(t.file("line-ends.py", line_ends))
t.lua [[ned.opt.editing.auto_pairs=true]]
for _, case in ipairs {
  { "X", "abX\r\ncdX\r\nef", 3, 8 },
  { "(", "ab()\r\ncd()\r\nef", 3, 9 },
  { "C-u 2 (", "ab((\r\ncd((\r\nef", 4, 10 },
  { "RET", split, 4, 10 },
  { "edit.newline", split, 4, 10 },
  { "edit.open_line", split, 2, 8 },
  { "M-x cursors.insert_numbers RET", "ab0\r\ncd1\r\nef", 3, 8 },
  { "<f3> <f3> <f4>", "ab0\r\ncd0\r\nef", 3, 8 },
  { "DEL", "abcdef", 2, 4 },
  { "<delete>", "abcdef", 2, 4 },
  { "edit.delete_word_backward", "abcdef", 2, 4 },
  { "edit.delete_word_forward", "abcdef", 2, 4 },
} do
  t.lua [[ned.view.current():set_selections({3,7}, {primary=2})]]
  if case[1]:match("^edit%.") then t.ok(run(case[1])) else t.keys(case[1]) end
  t.settle()
  t.expect_text("line-ends.py", case[2], case[1])
  local after = t.lua "return ned.view.current():selections()"
  t.eq(after[1].head, case[3], case[1])
  t.eq(after[2].head, case[4], case[1])
  t.ok(after[2].primary, case[1])
  t.ok(run("undo.buffer"))
  t.expect_text("line-ends.py", line_ends)
  local before = t.lua "return ned.view.current():selections()"
  t.eq(before[1].head, 3)
  t.eq(before[2].head, 7)
  t.ok(before[2].primary)
end
t.lua [[ned.view.current():set_selections({{head=1,mark=3},3}, {region="active"})]]
t.keys "X"
t.expect_text("line-ends.py", "aXX\ncd\r\nef", "a selection explicitly covering CR takes precedence")

t.open(t.file("pair-break.py", "a()\r\nb"))
t.lua [[ned.view.current():set_selections({2,4})]]
t.keys "DEL"
t.expect_text("pair-break.py", "ab", "delete an empty pair and a CRLF together")
t.lua [[ned.opt.editing.auto_pairs=false]]

t.open(t.file("backward.txt", "keep delete end"))
for _, cursors in ipairs { "7, 11", "{head=5, mark=7}, 11" } do
  t.lua(("ned.view.current():set_selections({%s}, {region='active'})"):format(cursors))
  t.ok(run("edit.delete_word_backward"))
  t.expect_text("backward.txt", "keep  end")
  t.eq(#t.lua "return ned.view.current():selections()", 1, "overlapping deletions merge")
  t.ok(run("undo.undo"))
  t.expect_text("backward.txt", "keep delete end")
end
t.lua "ned.view.current():set_selections({5, 11})"
t.ok(run("edit.delete_word_backward"))
t.expect_text("backward.txt", " end")

-- Removing the separator first joins two words. The left cursor still
-- deletes its original word, never the newly joined one.
t.open(t.file("forward.txt", "ab cd!xx"))
for _, case in ipairs {
  { "0, 2", "cd!xx" },
  { "0, {mark=2,head=3}", "cd!xx" },
  { "0, 1, 2, 3, {mark=5,head=6}", "xx" },
  { "5, {mark=6,head=7}", "ab cd" },
} do
  t.lua(("ned.view.current():set_selections({%s}, {region='active'})"):format(case[1]))
  t.ok(run("edit.delete_word_forward"))
  t.expect_text("forward.txt", case[2])
  t.ok(run("undo.undo"))
  t.expect_text("forward.txt", "ab cd!xx")
end

t.lua [[
  ned.buffer.current():set_span(1, 2, {read_only=true})
  ned.view.current():set_selections({0,3})
]]
t.ok(run("edit.delete_word_forward"))
t.expect_text("forward.txt", "ab !xx", "the other cursor still deletes its word")

-- Check each full target before merging the writable ones. The smaller selection
-- can succeed by itself, and a refusal elsewhere must not truncate a word.
for i, case in ipairs {
  { "abcdef xyz", "0,{head=2,mark=4}",   4, "abef xyz" },
  { "abcdef xyz", "0,{head=2,mark=4},7", 7, " xyz" },
  { "     xyz",   "0,{head=1,mark=3}",   4, "   xyz" },
  { "a() yz",     "2,{head=3,mark=2},6", 2, "a() y", "pairs.delete_backward" },
} do
  local name = ("protected-delete-%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua(([[
    ned.buffer.current():set_span(%d, %d, {read_only=true})
    ned.view.current():set_selections({%s}, {region="active"})
  ]]):format(case[3], case[3]+1, case[2]))
  t.ok(run(case[5] or "edit.delete_word_forward"))
  t.expect_text(name, case[4])
  t.ok(run("undo.undo"))
  t.expect_text(name, case[1], "one undo restores the writable parts")
end

-- Reusing another cursor's cut or join is valid only if the edit succeeded.
-- A protected word and a join that crosses the active selection both fail.
for i, case in ipairs {
  { "abc", "0,1", "edit.kill_word", "abc", {0,1}, 2,3 },
  { "one\ntwo", "4,6", "edit.kill_line_above", "one\ntwo", {4,6}, 0,4 },
  { "x\n    abc", "2,3,{mark=4,head=5}", "edit.join_previous", "x\n    abc", {2,3,5} },
  -- The inner expression can be cut. Clipping the outer cut would leave an unmatched ')'.
  { "(foo bar) tail", "0,1", "edit.kill_expression", "( bar) tail", {0,1} },
} do
  local name = ("overlap-%d.txt"):format(i)
  t.open(t.file(name, case[1]))
  t.lua(("ned.view.current():set_selections({%s}, {region='active'})"):format(case[2]))
  if case[6] then
    t.lua(("ned.buffer.current():set_span(%d, %d, {read_only=true})"):format(case[6], case[7]))
  end
  run(case[3])
  t.expect_text(name, case[4], case[3])
  local selections = t.lua "return ned.view.current():selections()"
  t.eq(#selections, #case[5], case[3])
  for j, head in ipairs(case[5]) do t.eq(selections[j].head, head, case[3]) end
end

-- A hook can change the destination without another command intervening.
-- The third press must never restore whitespace into a different gap.
t.open(t.file("other-gap.txt", "xx  zz  yy"))
for i, case in ipairs {
  { [[v:set_buffer(ned.buffer.get("other-gap.txt")); v:set_selections({2,6})]], "xx zz yy" },
  { [[v:set_selections({3,14})]], "abc z yyy" },
  { [[ned.buffer.current():insert(2, "        ")]], "a b c         z  yyy" },
} do
  local name = "gap" .. i .. ".txt"
  t.open(t.file(name, "a   b   c         z  yyy"))
  t.lua [[ned.view.current():set_selections({1,6})]]
  t.keys "M-SPC M-SPC"
  t.expect_text(name, "abc         z  yyy")
  t.lua("local v = ned.view.current(); " .. case[1])
  t.keys "M-SPC"
  t.eq(t.lua("return ned.buffer.current():text()"), case[2])
end

-- Two cursors in a protected gap must keep their positions and their
-- spacing slots, even when a third cursor can cycle its own whitespace.
t.open(t.file("spacing.txt", "aa   bb    cc"))
t.lua [[
  ned.view.current():set_selections({2,4,9})
  ned.buffer.current():set_span(2, 5, {read_only=true})
]]
for i, text in ipairs { "aa   bb cc", "aa   bbcc", "aa   bb    cc" } do
  t.keys "M-SPC"
  t.expect_text("spacing.txt", text)
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, 3)
  t.eq(sels[1].head, 2)
  t.eq(sels[2].head, 4)
  t.eq(sels[3].head, ({8,7,9})[i])
end

-- The failed multiline edit must skip both the removal and the restore.
t.open(t.file("protected-gap.txt", "a  \n  b  c"))
t.lua [[
  ned.view.current():set_selections({2,8})
  ned.buffer.current():set_span(3, 4, {read_only=true})
]]
for i, text in ipairs { "a  \n  b c", "a  \n  bc", "a  \n  b  c" } do
  t.keys(i == 1 and "C-u - M-SPC" or "M-SPC")
  t.expect_text("protected-gap.txt", text)
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(sels[1].head, 2)
  t.eq(sels[2].head, ({8,7,8})[i])
end

for i, word in ipairs { "http", "HTTP" } do
  local name = "case-" .. i .. ".txt"
  t.open(t.file(name, word))
  t.keys "C-SPC C-e C-x C-u"
  t.eq(t.lua "return ned.buffer.current().modified", word ~= "HTTP")
  t.type "!"
  t.expect_text(name, "HTTP!")
end

t.open(t.file("upper.txt", "ABC\nDEF"))
t.keys "C-f C-x SPC C-n C-f C-x C-u"
t.eq(t.lua "return ned.buffer.current().modified", false)
t.type "!"
t.expect_text("upper.txt", "AB!C\nDE!F")

t.lua [[ ned.opt.editing.auto_pairs = true ]]
for i, case in ipairs {
  { "C-f (", "a(b)c\ndef\nghi" },
  { "C-n C-n C-f (", "a(b)c\nd(e)f\ng(h)i" },
  { "C-n C-n C-f C-u 2 (", "a((c\nd((f\ng((i" },
} do
  local name = "pairs-" .. i .. ".py"
  t.open(t.file(name, "abc\ndef\nghi"))
  t.keys("C-f C-x SPC " .. case[1])
  t.expect_text(name, case[2])
end
t.lua [[ ned.opt.editing.auto_pairs = false ]]

t.open(t.file("commas.txt", "a,b,c"))
t.keys "M-z , C-x z"
t.expect_text("commas.txt", "c")

t.open(t.file("wide-hex.txt", "0x10000000000000000\n1"))
t.lua "ned.view.current():set_selections({0, 20})"
t.ok(run("cursors.increment"))
t.expect_text("wide-hex.txt", "0x10000000000000000\n2")
t.eq(t.lua "return ned.view.current():selections()[1].head", 18)
t.eq(run("edit.increment_number"), false)
t.expect_text("wide-hex.txt", "0x10000000000000000\n2")

t.open(t.file("numbering.txt", "10\n10"))
t.lua "ned.view.current():set_selections({0, 3})"
t.ok(run("cursors.increment"))
local numbered = t.lua "return ned.view.current():selections()"
t.eq(numbered[1].head, 1)
t.eq(numbered[2].head, 4)
t.keys "C-f 5"
t.expect_text("numbering.txt", "105\n115")

t.open(t.file("shared-number.txt", "r 99 6"))
t.lua "ned.view.current():set_selections({0, 2, 3, 5})"
t.ok(run("edit.increment_number"))
t.expect_text("shared-number.txt", "r 100 7")
local digits = t.lua "return ned.view.current():selections()"
t.eq(#digits, 2, "cursors targeting one number meet on its last digit")
t.eq(digits[1].head, 4)
t.eq(digits[2].head, 6)
t.keys "C-f !"
t.expect_text("shared-number.txt", "r 100! 7!")

-- Number commands use the heads. Another cursor's mark can lie in the digits.
t.open(t.file("marked-numbers.txt", "r 99 z 7"))
t.lua [[ned.view.current():set_selections({0, {mark=3,head=7}}, {region="active"})]]
t.ok(run("edit.increment_number"))
t.expect_text("marked-numbers.txt", "r 100 z 8")
t.ok(run("undo.undo"))
t.expect_text("marked-numbers.txt", "r 99 z 7")
t.eq(t.lua "return ned.view.current():selections()[2].mark", 3)
t.type "!"
t.expect_text("marked-numbers.txt", "!r 99 z !7", "undo restores marks without activating them")

t.open(t.file("protected-numbers.txt", "r 99 z 7"))
t.lua [[
  ned.buffer.current():set_span(2,4,{read_only=true})
  ned.view.current():set_selections({0, {mark=3,head=7}}, {region="active"})
]]
t.ok(run("edit.decrement_number"))
t.expect_text("protected-numbers.txt", "r 99 z 6")

t.open(t.file("shared-sign.txt", "-1 -2"))
t.lua "ned.view.current():set_selections({0, 1, 3, 4})"
t.ok(run("edit.increment_number"))
t.expect_text("shared-sign.txt", "0 -1")
t.keys "C-f !"
t.expect_text("shared-sign.txt", "0! -1!")

t.open(t.file("number.txt", (" "):rep(62) .. "0x10\n-170141183460469231731687303715884105728"))
t.ok(run("edit.increment_number"))
t.lua "ned.view.current():set_selections({67})"
t.ok(run("edit.increment_number"))
t.expect_text("number.txt", (" "):rep(62) .. "0x11\n-170141183460469231731687303715884105727")

t.open(t.file("page.txt", ("abcd\n"):rep(120)))
t.settle()
local rows=t.lua "return ned.view.current():geometry().rows"
local at=(rows-1)*5+3
t.lua(("ned.view.current():set_selections({%d})"):format(at))
t.ok(run("view.page_down",0))
t.eq(t.lua "return ned.view.current():selections()[1].head",at)

t.open(t.file("classic.txt", "first  \rsecond\t\r \r"))
t.eq(t.lua "return ned.buffer.current():line_count()", 3)
t.ok(run("whitespace.cleanup"))
t.expect_text("classic.txt", "first\nsecond\n")

local converted = t.file("converted.txt", "first\nsecond\n")
t.open(converted)
t.lua [[ ned.spawn(function() ned.command.run("file.set_line_endings", { "CR" }) end) ]]
t.settle()
t.eq(t.lua "return ned.buffer.current().eol", "CR")
t.ok(run("move.down"))
t.eq(t.lua "return ned.view.current():selections()[1].head", 6)
t.ok(run("edit.newline"))
t.eq(t.lua "return ned.buffer.current():line_count()", 3)
t.ok(run("file.save"))
local disk = assert(io.open(converted, "rb"))
t.eq(disk:read("a"), "first\r\rsecond\r")
disk:close()

t.open(t.file("align.txt","a x\nlong yy\n"))
t.lua [[ ned.opt.regex.syntax = "python" ]]
t.lua [[
  ned.view.current():set_selections({{mark=0, head=11}}, {region="active"})
  ned.spawn(function() ned.command.run("edit.align_regexp") end)
]]
t.settle()
t.type "x|yy"
t.keys "RET"
t.settle()
t.expect_text("align.txt","a    x\nlong yy\n")

t.open(t.file("late.txt","a =\nlong =\n"))
t.lua [[
  local w=ned.view.current()
  w:set_selections({{mark=0,head=11}}, {region="active"})
  ned.spawn(function() aligned=pcall(ned.command.run,"edit.align_regexp") end)
]]
t.settle()
t.lua [[ ned.buffer.get("late.txt"):insert(0,"new\n") ]]
t.type "="
t.keys "RET"
t.settle()
t.eq(t.lua "return aligned",false)
t.expect_text("late.txt","new\na =\nlong =\n")

-- Each line needs little padding, but together they would add over 64 MiB.
local wide = ("=\n"):rep(4096) .. ("a"):rep(16385) .. "="
t.open(t.file("wide.txt", wide))
t.lua [[
  local last = ned.buffer.current():len()
  ned.view.current():set_selections({{mark=0,head=last}}, {region="active"})
]]
local function refused_padding()
  t.ok(t.lua "return tostring(reason):find('more than 64 MiB', 1, true) ~= nil")
  t.expect_text("wide.txt", wide)
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, 1)
  t.eq(sels[1].head, #wide)
  t.eq(sels[1].mark, 0)
end
t.eq(run("cursors.mark_all_dwim", 1), false)
refused_padding()
t.lua [[
  aligned, reason = nil, nil
  ned.spawn(function() aligned, reason = pcall(ned.command.run, "edit.align_regexp") end)
]]
t.settle()
t.type "="
t.keys "RET"
t.settle()
t.eq(t.lua "return aligned", false)
refused_padding()

-- Wrapped rows are possible even with no logical lines left.
t.open(t.file("wrapped.txt", ("x "):rep(10001)))
t.lua [[
  original = ned.window.current()
  ned.option.set("ui.truncate_lines", false, {buffer = original.buffer})
  ned.spawn(function() pcall(ned.command.run, "cursors.mark_next", {}, {prefix = 10001}) end)
]]
t.settle()
t.ok(t.screen():find("Make 10002 cursors?", 1, true), t.screen())
t.keys "n"
t.settle()
t.eq(t.lua "return #original:selections()", 1)

local function mark_all()
  t.lua [[ned.spawn(function()
    pcall(ned.command.run, "cursors.mark_all_dwim", {}, {prefix = 1})
  end)]]
  t.settle()
  t.ok(t.screen():find("Make 10001 cursors?", 1, true), t.screen())
end
t.lua [[original:set_selections({{mark=0,head=1}, {mark=2,head=3}}, {primary=1,region="active"})]]
mark_all()
t.keys "n"
t.settle()
t.eq(t.lua "return #original:selections()", 2)
mark_all()
t.lua [[original:set_selections({7})]]
t.keys "y"
t.settle()
t.eq(t.lua "return #original:selections()", 1)
t.eq(t.lua "return original:selections()[1].head", 7)

-- The confirmation covers the original lines. Changing just the selection
-- while the question is open must not authorize a different set of cursors.
t.open(t.file("starts.txt", ("a\n"):rep(10000) .. "end"))
t.lua [[
  original = ned.window.current()
  original:set_selections({{mark=0,head=20001}}, {region="active"})
  ned.spawn(function() starts_ok=pcall(ned.command.run, "cursors.line_starts") end)
]]
t.settle()
t.ok(t.screen():find("Make 10001 cursors?", 1, true), t.screen())
t.lua [[original:set_selections({3, 7})]]
t.keys "y"
t.settle()
t.eq(t.lua "return starts_ok", false)
local kept = t.lua "return original:selections()"
t.eq(#kept, 2)
t.eq(kept[1].head, 3)
t.eq(kept[2].head, 7)

t.open(t.file("mark-region.txt", "foo\nfoo\nbar bar\n"))
t.lua [[original = ned.window.current()]]
local function mark_region()
  t.lua [[
    original:set_selections({{mark=0,head=7}}, {region="active"})
    ned.spawn(function() marked_ok=pcall(ned.command.run, "cursors.mark_all_dwim") end)
  ]]
  t.settle()
  t.ok(t.screen():find("Mark all in region", 1, true), t.screen())
end
mark_region()
t.lua [[original:set_selections({{mark=8,head=15}}, {region="active"})]]
t.type "bar"
t.keys "RET"
t.settle()
t.eq(t.lua "return marked_ok", false)
kept = t.lua "return original:selections()"
t.eq(#kept, 1)
t.eq(kept[1].mark, 8)
t.eq(kept[1].head, 15)
mark_region()
t.type "foo"
t.keys "RET"
t.settle()
t.eq(t.lua "return marked_ok", true)
t.eq(t.lua "return #original:selections()", 2)

t.open(t.file("wrap.txt", "old"))
t.lua [[
  original = ned.window.current()
  original:set_selections({{mark=0,head=3}}, {region="active"})
  ned.spawn(function() wrapped=pcall(ned.command.run, "edit.wrap_pair") end)
]]
t.settle()
t.lua [[
  local b = ned.buffer.create {name = "replacement"}
  b:insert(0,"new")
  original:set_buffer(b)
  original:set_selections({{mark=0,head=3}}, {region="active"})
]]
t.keys "("
t.settle()
t.eq(t.lua "return wrapped", false)
t.expect_text("wrap.txt", "old")
t.expect_text("replacement", "new")

-- A kill hook may change the name before the modified-buffer question.
t.open(t.file("old-title.txt", "work"))
t.lua [[
  local b = ned.buffer.current()
  b:insert(0, "new ")
  b:on("buffer.kill_query", function()
    b.name = "latest-title.txt"
    return true
  end)
  ned.spawn(function() ned.command.run("buffer.kill_current") end)
]]
t.settle()
t.ok(t.screen():find("Buffer latest-title.txt modified", 1, true), t.screen())
t.keys "n"
t.settle()
t.expect_text("latest-title.txt", "new work")
