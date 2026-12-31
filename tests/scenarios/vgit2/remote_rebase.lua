-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An interactive rebase on an ssh host edits the host's todo list, visited by its remote name.
-- ext: git, proc

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end

t.file("repo/README", "third\n")
g.git("commit", "-qam", "Third")
t.open(g.host .. "/README")
g.wait(function() return t.buffer("README") == "third\n" end, "the remote file")
g.command("git.rebase_interactive")
g.wait(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "the first commit")
g.wait(function()
  return t.lua [[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find("Second", 1, true)
    if at then ned.view.current():set_selections({ at - 1 }) end
    return at ~= nil
  ]]
end, "the log")
t.keys "."
g.visits(".git/rebase-merge/git-rebase-todo")
t.ok(t.buffer("git-rebase-todo"):find("^pick %x+ [# ]*Second\npick %x+ [# ]*Third\n"), t.buffer("git-rebase-todo"))
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 2, col = 0 } }) ]]
g.command("git.rebase_drop")
t.keys "C-c C-c"
g.wait(function() return g.git("log", "--format=%s") == "Second\nBase" end, "the list git reads on the host")
