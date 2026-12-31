-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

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
