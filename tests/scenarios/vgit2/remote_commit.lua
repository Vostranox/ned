-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Remote Git commits open in ned even though the host lacks the local ned-edit helper.
-- ext: api, git, proc

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end
t.ok(t.api.start().edit, "the ned-edit helper exists (cargo build -p ned)")

t.file("repo/README", "third\n")
g.git("add", "README")
t.open(g.host .. "/README")
g.wait(function() return t.buffer("README") == "third\n" end, "the remote file")
g.command("git.commit_create")
g.visits(".git/COMMIT_EDITMSG")
t.lua [[ ned.buffer.current():insert(0, "Third") ]]
t.keys "C-c C-c"
g.wait(function() return g.git("log", "-1", "--format=%s") == "Third" end, "the commit is made")

g.command("git.rebase_reword_commit")
g.wait(function()
  return tostring(t.echo()):find("requires ned-edit, which does not run on a remote host", 1, true)
end, "a reword, which needs the helper, says so")
t.eq(g.helper(), "", "the host never gets this machine's editor")
