-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Inside one command the next selection read must see the edit just made.
local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
  ned.keymap.set("global", "<f8>", "command.repeat")
  ned.keymap.set("global", "<f10>", "select.inside")
  ned.keymap.set("global", "<f11>", "select.expression")
  ned.command.define("test.after_edit", {
    doc = "Run a command after changing text before point.",
    flags = { "keep_selection" },
    run = function(cx)
      if _G.remove then
        cx.buffer:delete(2, 4)
      else
        cx.buffer:insert(0, _G.prefix)
      end
      ned.command.run(_G.action, {}, { prefix = _G.count })
    end,
  })
]]
t.ok(ok, err)

local function after_edit(command, inserted, count)
  t.lua(([[
    _G.action, _G.prefix, _G.remove, _G.count = %q, %q, %s, %s
    ned.spawn(function() ned.command.run("test.after_edit") end)
  ]]):format(command, inserted or "", tostring(inserted == nil), tostring(count)))
  t.settle()
end

for _, cmd in ipairs { "cursors.unmark_next", "cursors.mark_next" } do
  t.open(t.file(cmd .. ".txt", "abcdef"))
  t.lua [[ned.view.current():set_selections({0, 2, 4}, {primary=1})]]
  after_edit(cmd, nil, cmd == "cursors.mark_next" and -1 or nil)
  t.eq(t.lua "return #ned.view.current():selections()", 1, "remove the merged cursor once")
end

for _, cmd in ipairs { "select.expression", "select.inside", "select.line" } do
  t.open(t.file(cmd .. ".rs", "a (word)"))
  t.lua [[ned.view.current():set_selections({{head=4, mark=1}})]]
  after_edit(cmd, "xx ")
  t.lua [[ned.spawn(function() ned.command.run("mark.pop") end)]]
  t.settle()
  t.eq(t.lua "return ned.view.current():selections()[1].mark", 4, cmd .. " saved the moved mark")
end

-- A failed search must not turn an old, invisible mark into selected text
-- when another cursor finds a match.
t.open(t.file("inside.rs", 'keep "x"'))
t.lua [[ned.view.current():set_selections({{head=0,mark=4},6},{region="inactive"})]]
t.keys "<f10>"
t.type "A"
t.expect_text("inside.rs", 'Akeep "A"')

t.open(t.file("expression.rs", "(one) ) keep"))
t.lua [[ned.view.current():set_selections({0,{head=6,mark=12}},{region="inactive"})]]
t.keys "<f11>"
t.type "A"
t.expect_text("expression.rs", "A A) keep")

t.open(t.file("outside.rs", "no pair"))
t.lua [[ned.view.current():set_selections({{head=0,mark=2},{head=3,mark=7}},{region="inactive"})]]
t.keys "<f10>"
local unchanged = t.lua "return ned.view.current():selections()"
t.eq(unchanged[1].mark, 2, "all searches failed, preserve the inactive marks")
t.eq(unchanged[2].mark, 7)

t.open(t.file("paragraph.txt", "last word"))
t.lua [[ned.view.current():set_selections({2})]]
after_edit("select.paragraph", "first\n\n")
t.eq(t.lua "return ned.view.current():selections()[1].head", 6, "the blank line before the original paragraph")
t.eq(t.lua "return ned.view.current():selections()[1].mark", 16, "marked up to its end")

t.open(t.file("comment.c", "word"))
t.lua [[ned.view.current():set_selections({4})]]
after_edit("edit.electric_newline", "int x;\n/* ")
t.expect_text("comment.c", "int x;\n/* word\n * ")

t.open(t.file("position.txt", "ax"))
t.lua [[ned.view.current():set_selections({1})]]
after_edit("help.describe_position", "before ")
t.ok(t.buffer("Help"):find("Char: x ", 1, true), t.buffer("Help"))

-- A repeat must not retarget a deletion when a hook switches the window's buffer.
t.open(t.file("repeat-other.txt", "keep these words"))
t.open(t.file("repeat-source.txt", "abcdef"))
t.lua [[ ned.view.current():set_selections({2, 5}, {primary=2}) ]]
t.keys "DEL"
t.expect_text("repeat-source.txt", "acdf")
t.lua [[
  ned.on("command.pre", function()
    local v = ned.view.current()
    v:set_buffer(ned.buffer.get("repeat-other.txt"))
    v:set_selections({3, 8})
  end, {once=true})
]]
t.keys "<f8>"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.eq(t.lua "return ned.buffer.current().name", "repeat-other.txt")
t.expect_text("repeat-other.txt", "keep these words")
t.expect_text("repeat-source.txt", "acdf")

-- Repeating a prompt edit intentionally returns to the prompt.
t.lua [[ ned.spawn(function() _G.repeat_answer = ned.prompt.text { prompt = "Text: " } end) ]]
t.settle()
t.type "abc"
t.keys "DEL <f8> RET"
t.settle()
t.eq(t.lua "return repeat_answer", "a")
t.expect_text("repeat-other.txt", "keep these words")

-- Neither a prompt nor the expression itself may redirect result insertion.
local original = t.file("source.lua", "6 * 7")
local other = t.file("other.lua", "switched = true")
t.open(other)
t.open(original)
t.lua [[ _G.eval_window = ned.window.current() ]]
t.keys "C-u M-:"
t.type "prompt_ran = true; return 42"
t.lua [[ eval_window:set_buffer(ned.buffer.get("other.lua")) ]]
t.keys "RET"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.eq(t.lua "return prompt_ran or false", false)
t.expect_text("other.lua", "switched = true")

t.open(original)
t.keys "C-u M-:"
t.type 'ned.window.current():set_buffer(ned.buffer.get("other.lua")); return 42'
t.keys "RET"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.expect_text("other.lua", "switched = true")
t.expect_text("source.lua", "6 * 7")

-- A pre-command hook must not redirect evaluation to a different file.
t.open(original)
t.lua [[
  ned.keys.set("global", "<f12>", "lua.eval_buffer")
  ned.on("command.pre", function()
    ned.window.current():set_buffer(ned.buffer.get("other.lua"))
  end, {once = true})
]]
t.keys "<f12>"
t.settle()
t.expect_echo "The buffer changed while the edit was prepared"
t.eq(t.lua "return switched or false", false)
