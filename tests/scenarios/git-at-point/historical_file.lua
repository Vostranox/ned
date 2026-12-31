-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: git
-- Restoring a historical file asks before overwriting an ignored worktree file.

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local path = "src/old [name].txt"
t.file(g.dir .. "/" .. path, "historical contents\n")
g.git("add", "--", path)
g.git("commit", "-qm", "Add historical file", "--", path)
local old = g.git("rev-parse", "HEAD")
g.git("rm", "--", path)
g.git("commit", "-qm", "Remove historical file", "--", path)
t.file(g.dir .. "/.git/info/exclude", "/src/old*\n")
t.file(g.dir .. "/" .. path, "ignored local contents\n")
t.eq(g.git("status", "--porcelain", "--", path), "", "Ordinary status omits the ignored destination")
g.command("git.log_current")
g.point("log: demo", "Add historical file")
t.keys "RET"
g.point("revision: demo", "new file   " .. path)
local function checkout()
  t.keys "X f"
  g.selected(path)
  t.keys "RET"
  g.selected(old)
  t.keys "RET"
  g.wait(function() return (t.buffer("Minibuf-1") or ""):find("discarding uncommitted changes", 1, true) end,
    "Asked before overwriting the ignored file")
end
local index = g.git("write-tree")
checkout()
t.keys "n"
g.wait(function() return t.lua "return ned.buffer.current().name" == "revision: demo" end, "Returned to the revision")
local f = assert(io.open(g.dir .. "/" .. path, "rb"))
t.eq(f:read("*a"), "ignored local contents\n", "Declining preserved the worktree file")
f:close()
t.eq(g.git("write-tree"), index, "Declining preserved the index")
checkout()
t.keys "y"
g.wait(function() return g.git("ls-files", "--", path) == path end, "Restored the missing path")
t.eq(g.git("show", ":" .. path), "historical contents", "The index contains the selected revision")
