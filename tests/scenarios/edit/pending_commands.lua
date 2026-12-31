-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Inside one command the next selection read must see the edit just made.
local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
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
