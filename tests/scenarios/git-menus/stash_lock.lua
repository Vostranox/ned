-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Git applied the stash before ned could lock the reflog for its guarded drop.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.git("stash", "push", "-m", "changes")
local oid = g.git("rev-parse", "stash@{0}")
local before = g.git("stash", "list")
g.command("git.stash_branch")
g.selected("stash@{0}")
t.type "stash@{1}"
t.keys "RET"
g.wait(function() return t.screen():find("Branch name", 1, true) end, "branch prompt")
t.type "--"
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(g.git("branch", "--show-current"), "main")
t.eq(g.git("stash", "list"), before)

local lock = assert(io.open(g.dir .. "/.git/logs/refs/stash.lock", "wb"))
lock:close()
for _, branch in ipairs({ false, true }) do
  g.command(branch and "git.stash_branch" or "git.stash_pop")
  g.selected("stash@{0}")
  t.keys "RET"
  if branch then
    g.wait(function() return t.screen():find("Branch name", 1, true) end, "branch prompt")
    t.type "rescue"
    t.keys "RET"
  end
  g.wait(function() return tostring(t.echo()):find("Stash kept", 1, true) end, "drop refused")
  t.eq(g.git("rev-parse", "stash@{0}"), oid)
  t.eq(g.git("branch", "--show-current"), branch and "rescue" or "main")
  t.ok(g.git("diff", "--cached", "--name-only"):find("b.py", 1, true))
  local applied = branch and "Created and switched to rescue" or "Applied stash"
  t.ok(tostring(t.echo()):find(applied, 1, true), tostring(t.echo()))
  if not branch then g.git("restore", "--staged", "--worktree", ".") end
end
