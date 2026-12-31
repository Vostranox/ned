-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Visible undo trees stay separate across tabs. A hidden tree can serve a new source window.

local t = ned.test
t.scheme "emacs"
local function run(command)
  t.lua(("ned.spawn(function() ned.command.run(%q) end)"):format(command))
  t.settle()
end

local function open(name, c)
  t.open(t.file(name,""))
  t.lua(("ned.buffer.current():insert(0,%q)"):format(c))
  t.lua [[source = ned.window.current()]]
  run("undo.tree")
end
open("first.txt","a")
t.lua [[tree = ned.buffer.current(); source:select()]]
run("undo.tree")
t.ok(t.lua "return ned.buffer.current() == tree", "the source reuses its open tree")
run("window.delete")
t.ok(t.lua "return ned.window.current() == source and #ned.window.list() == 1", "the popup closed")
run("undo.tree")
t.ok(t.lua "return ned.buffer.current() == tree", "the closed popup reuses its tree")

t.lua [[
  ned.tab.new {name="other"}
  ned.window.current():set_buffer(source.buffer)
]]
run("undo.tree")
t.ok(t.lua "return ned.buffer.current() ~= tree", "the first tab still shows its tree")
t.lua [[other_tree = ned.buffer.current()]]
run("window.delete")
t.lua [[ned.buffer.get("first.txt").name = "renamed.txt"]]
open("other/first.txt","b")
t.ok(t.lua "return ned.buffer.current() == other_tree", "the new source can reuse the hidden tree")
t.lua "ned.tab.select(1)"
t.keys "<left>"
t.eq(t.buffer("renamed.txt"),"")
t.eq(t.buffer("first.txt"),"b")
t.lua "ned.tab.select(2)"
t.keys "<left>"
t.eq(t.buffer("first.txt"),"")

t.keys "<right>"
t.eq(t.buffer("first.txt"),"b")
t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "first.txt" then
      local other = ned.buffer.create {name = "unrelated"}
      other:insert(0, "c")
      w:set_buffer(other)
    end
  end
]]
t.keys "<left>"
t.eq(t.buffer("unrelated"),"c")
t.eq(t.buffer("first.txt"),"b")
