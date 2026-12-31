-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local git, refs = g.git, "refs: demo"
local function press(keys)
  t.keys(keys)
  t.ok(t.git.wait(20000))
end
git("stash", "push", "-qu")
git("remote", "add", "team/east", "../origin.git")
git("fetch", "-q", "team/east")
git("remote", "set-head", "team/east", "main")
git("tag", "main", "feature/x")
git("update-ref", "refs/heads/-draft", "feature/x")
press "M-x git.status_dwim RET"
press "y"
press "r"
t.type "all"
press "RET"
press "y"
press "c"
local listing = t.buffer(refs)
t.ok(listing:find("Remote team/east (2)", 1, true), listing)
t.ok(listing:match("@ heads/main%s+0 "), listing)
g.point(refs, "tags/main")
press "y"
press "o"
press "RET"
t.ok(t.buffer(refs):find("@ tags/main", 1, true), t.buffer(refs))
press "y"
press "o"
t.type "gone"
press "M-RET"
t.ok(t.buffer(refs):find("@ tags/main", 1, true), t.buffer(refs))

g.point(refs, "-draft")
press "RET"
local revision = t.buffer("revision: demo")
t.ok(revision:find(git("log", "-1", "--format=%s", "feature/x"), 1, true), revision)
press "q"
g.point(refs, "-draft")
press "b"
press "b"
press "RET"
t.eq(git("branch", "--show-current"), "-draft")
