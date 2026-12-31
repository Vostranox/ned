-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
g.git("config", "diff.renames", "false")
g.git("config", "status.renames", "false")
g.git("mv", "README.md", "guide.md")
g.git("update-index", "--assume-unchanged", "guide.md")
t.file(g.dir .. "/guide.md", "private edits\n")
t.open(g.dir .. "/guide.md")
g.command("git.diff_staged")
local name = "diff: linear"
g.point(name, "new file   guide.md")
g.command("git.diff_toggle_file_filter")
g.selected("guide.md")
t.keys "RET"
g.wait(function()
  local text = t.buffer(name) or ""
  return text:find("new file   guide.md", 1, true) and not text:find("README.md", 1, true)
end, "the staged addition is independent of the deletion")
g.point(name, "new file   guide.md")
g.command("git.discard")
g.wait(function() return t.screen():find('Discard staged changes in "guide.md"?', 1, true) end,
  "discard removes only the index entry")
t.keys "y"
g.wait(function() return g.git("ls-files", "--", "guide.md") == "" end, "the addition was unstaged")
t.eq(g.git("diff", "--cached", "--name-only"), "README.md", "the deletion stays staged")
local file = assert(io.open(g.dir .. "/guide.md", "rb"))
t.eq(file:read("a"), "private edits\n")
file:close()
