-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A release tag's proposed message and a new tag's explicit edit both open on the host.
-- ext: api, git, proc

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/ssh-host.lua")
if not g then return end
t.ok(t.api.start().edit)
t.open(g.host .. "/README")
g.wait(function() return t.buffer("README") == "second\n" end, "the remote file")
local function tag(keys)
  g.status()
  t.keys "t"
  g.wait(function() return (t.buffer("menu") or ""):find("release", 1, true) end, "tag menu")
  t.keys(keys)
end
local function edit(name, text)
  g.visits(".git/TAG_EDITMSG")
  t.lua(("ned.buffer.current():insert(0, %q)"):format(text .. "\n\n"))
  t.keys "C-c C-c"
  g.wait(function() return g.git("tag", "--list", name) == name end, "created " .. name)
  t.ok(t.git.wait(20000))
  t.eq(g.git("tag", "--list", "--format=%(contents:subject)", name), text)
end

tag("- a r")
g.answer("Create first release tag", "v1.0")
g.visits(".git/TAG_EDITMSG")
t.ok(t.buffer("TAG_EDITMSG"):find("Repo 1.0", 1, true), t.buffer("TAG_EDITMSG"))
edit("v1.0", "First release")
g.wait(function() return t.lua "return ned.buffer.current().mode" == "git-refs" end, "release refs")
t.open(g.host .. "/README")
g.visits("README")
tag("- e t")
g.answer("Create tag", "reviewed")
g.answer("Place tag on", "main")
edit("reviewed", "Reviewed on the host")

t.open(g.host .. "/README")
g.visits("README")
tag("- a t")
g.answer("Create tag", "cancelled")
g.answer("Place tag on", "main")
g.visits(".git/TAG_EDITMSG")
t.keys "C-c C-k"
t.ok(t.git.wait(20000))
t.eq(g.git("tag", "--list", "cancelled"), "")
t.eq(g.helper(), "")
