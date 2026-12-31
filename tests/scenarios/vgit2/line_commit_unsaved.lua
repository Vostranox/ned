-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Line history follows the displayed text across unsaved edits that shift its line number.
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

t.file(g.dir .. "/pair.txt", "one\n")
g.git("add", "pair.txt")
g.git("commit", "-qm", "Add one")
local one = g.git("rev-parse", "--short", "HEAD")
t.file(g.dir .. "/pair.txt", "one\ntwo\n")
g.git("commit", "-qam", "Add two")
local head = g.git("rev-parse", "HEAD")

t.open(g.dir .. "/pair.txt")
t.lua [[
  ned.buffer.current():insert(0, "zero\n")
  ned.view.current():set_selections({ #"zero\n" })
]]
g.command("git.edit_line_commit")
g.wait(function()
  return t.screen():find(("Rebase to edit %s \"Add one\", rewriting 1 commit after it?"):format(one), 1, true)
end, "the commit of line `one` is offered")
t.keys "n"
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", "HEAD"), head)

t.lua "ned.view.current():set_selections({ 0 })"
g.command("git.edit_line_commit")
g.wait(function() return tostring(t.echo()):find("The line is not committed yet", 1, true) end, "an unsaved line")
