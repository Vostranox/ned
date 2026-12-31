-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.file(g.dir .. "/sub/old", "nested\n")
t.file(g.dir .. "/gone", "content\n")
t.file(g.dir .. "/saved", "original\n")
t.file(g.dir .. "/binary", "old\0image")
g.git("add", "sub/old", "gone", "saved", "binary")
g.git("commit", "-qm", "files")
g.git("rm", "-q", "sub/old", "gone", "saved")
t.file(g.dir .. "/sub", "replacement\n")
t.file(g.dir .. "/saved", "replacement\n")
t.file(g.dir .. "/binary", "new\0image")
g.git("add", "binary")
g.command("git.status_dwim")
g.point("linear", "Staged changes")
t.keys "M-4"
for _, name in ipairs { "saved", "sub/old", "gone", "binary" } do
  g.point("linear", (name == "binary" and "modified   " or "deleted    ") .. name)
  t.keys "k"
  g.wait(function() return t.screen():find("y or n", 1, true) end, "Discard " .. name)
  t.keys "y"
  g.wait(function() return g.git("diff", "--cached", "--", name) == "" end, "Unstaged " .. name)
  if name == "sub/old" then
    local f = assert(io.open(g.dir .. "/sub", "rb"))
    t.eq(f:read("a"), "replacement\n")
    f:close()
  elseif name == "saved" then
    t.ok(g.git("diff", "--", name):find("+replacement", 1, true), "kept the replacement")
  else
    t.eq(g.git("status", "--short", "--", name), "", "restored " .. name .. " on disk too")
  end
end
