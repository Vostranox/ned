-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.file(g.dir .. "/sub/old", "nested\n")
t.file(g.dir .. "/gone", "content\n")
t.file(g.dir .. "/saved", "original\n")
t.file(g.dir .. "/binary", "old\0image")
t.file(g.dir .. "/nest", "tracked\n")
g.git("add", "sub/old", "gone", "saved", "binary", "nest")
g.git("commit", "-qm", "files")
assert(os.remove(g.dir .. "/nest"))
t.file(g.dir .. "/nest/notes", "keep my notes\n")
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

-- The staged deletion is now unstaged. Restoring the missing leaf with git
-- restore would silently remove the parent's replacement file or a whole tree.
g.point("linear", "Unstaged changes")
t.keys "M-4"
for _, case in ipairs {
  { "sub/old", "sub blocks the restore", "sub", "replacement\n" },
  { "nest", "Cannot restore over nest", "nest/notes", "keep my notes\n" },
} do
  g.point("linear", "deleted    " .. case[1])
  t.keys "k"
  g.wait(function() return tostring(t.echo()):find(case[2], 1, true) end, case[2])
  local f = assert(io.open(g.dir .. "/" .. case[3], "rb"))
  t.eq(f:read("a"), case[4])
  f:close()
end
