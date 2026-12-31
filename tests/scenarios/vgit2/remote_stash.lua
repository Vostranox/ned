-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A stash made in a repository on an ssh host names its temporary index as the host does.
-- ext: git, proc

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end

t.file("repo/README", "staged\n")
g.git("add", "README")
t.file("repo/README", "work tree\n")
t.open(g.host .. "/README")
g.wait(function() return t.buffer("README") == "work tree\n" end, "the remote file")
g.command("git.snapshot_index")
g.wait(function() return g.git("stash", "list") ~= "" end, "the stash is made")
t.eq(g.git("show", "stash@{0}:README"), "staged")
t.ok(t.git.wait(20000))
g.command("git.snapshot_both")
g.wait(function() return t.git.git(g.dir, "rev-parse", "-q", "--verify", "stash@{1}").code == 0 end, "the second one")
t.eq(g.git("show", "stash@{0}:README"), "work tree")
local left = t.proc.run("sh", "-c", "ls '" .. g.dir .. "/.git' | grep -c index.ned || true")
t.eq((left.stdout or ""):gsub("%s", ""), "0", "the temporary indexes are gone")
