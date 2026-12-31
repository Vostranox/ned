-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A host edits one message at a time. Asking to edit several stops a move before it switches branches.
-- ext: api, git, proc

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end
t.ok(t.api.start().edit)
local main = g.git("rev-parse", "HEAD")
g.git("switch", "-q", "-c", "topic")
t.file("repo/new", "third\n")
g.git("add", "new")
g.git("commit", "-qm", "Third")
local topic = g.git("rev-parse", "HEAD")
g.git("switch", "-q", "main")
t.open(g.host .. "/README")
g.wait(function() return t.buffer("README") == "second\n" end, "the remote file")
local function edit(subject)
  g.visits(".git/COMMIT_EDITMSG")
  t.lua(("ned.buffer.current():insert(0, %q)"):format(subject .. "\n\n"))
  t.keys "C-c C-c"
  g.wait(function() return g.git("log", "-1", "--format=%s") == subject end, subject)
  t.ok(t.git.wait(20000))
end
local function pick(action)
  t.keys "A"
  g.wait(function() return (t.buffer("menu") or ""):find("Harvest", 1, true) end, "cherry-pick menu")
  t.keys("- e " .. action)
end

g.status()
pick("A")
g.answer("Cherry-pick", "topic")
edit("Edited pick")
g.command("git.revert_and_commit")
g.answer("Revert commit", "HEAD")
edit("Edited revert")
t.eq(g.git("diff", "--stat", main, "HEAD"), "")

local tip = g.git("rev-parse", "HEAD")
g.command("git.log_current")
g.wait(function() return (t.buffer("log: repo") or ""):find("Edited pick", 1, true) end, "the log")
t.ok(t.git.wait(20000))
local text = t.buffer("log: repo")
local first, last = text:find("Edited revert", 1, true), text:find("Edited pick", 1, true)
t.lua(("ned.view.current():set_selections({{mark = %d, head = %d}}, {region = 'active'})"):format(first, last))
pick("d")
g.answer("Move 2 cherries to branch", "topic")
g.wait(function() return tostring(t.echo()):find("one message at a time", 1, true) end, "refused before switching")
t.ok(t.git.wait(20000))
t.eq(g.git("branch", "--show-current"), "main")
t.eq(g.git("rev-parse", "main"), tip)
t.eq(g.git("rev-parse", "topic"), topic)
t.eq(g.helper(), "")
