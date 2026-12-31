-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Restoring from a blob defaults to its path and preserves edits to neighboring files.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local sibling = g.git("diff", "--", "a.txt")
t.open(g.dir .. "/README.md")
g.command("git.find_file")
g.selected("main")
t.keys "RET"
g.selected("README.md")
t.keys "RET"
g.wait(function() return t.lua [[ return ned.buffer.current().name:find("README.md @ ", 1, true) == 1 ]] end,
  "Opened a historical blob")
t.file(g.dir .. "/README.md", "changed\n")
g.command("git.file_restore")
g.selected("README.md")
t.keys "RET"
g.wait(function() return t.screen():find("Restore README.md?", 1, true) end, "Confirmed just the file")
t.keys "y"
g.wait(function() return g.git("diff", "--", "README.md") == "" end, "Restored README.md")
t.eq(g.git("diff", "--", "a.txt"), sibling, "The sibling kept its edits")

g.command("buffer.read_only_toggle")
t.lua [[ edited = ned.buffer.current(); edited:insert(0, "mine\n") ]]
t.open(g.dir .. "/README.md")
g.command("git.find_file")
g.selected("main")
t.keys "RET"
g.selected("README.md")
t.keys "RET"
g.wait(function() return t.lua [[ return ned.buffer.current().name:find("README.md @ ", 1, true) == 1 ]] end,
  "Reopened the historical blob")
t.ok(t.lua [[ return edited.modified and edited:text(0, 5) == "mine\n" ]], "the edit survives")
t.ok(t.lua [[ return ned.buffer.current().read_only ]], "the second visit opens a fresh snapshot")
