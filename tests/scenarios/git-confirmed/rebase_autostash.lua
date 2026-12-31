-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("Topic", { ["a.txt"] = "topic\n", ["b.txt"] = "topic\n" })
r.git("switch", "-q", "main")
r.commit("Main", { ["a.txt"] = "main\n" })
r.write("b.txt", "mine\n")
t.eq(t.git.git(r.dir, "rebase", "--autostash", "topic").code, 1)
local oid = assert(r.read(".git/rebase-merge/autostash")):match("%x+")
-- Finishing rebase conflicts in b.txt. Git cannot store the autostash.
r.write(".git/refs/stash.lock", "")
r.open()
r.run "git.rebase_skip"
r.echoes("refs/wip/autostash/" .. oid)
r.idle()
t.eq(r.read(".git/rebase-merge/autostash"), nil)
t.eq(r.git("show", "refs/wip/autostash/" .. oid .. ":b.txt"), "mine")
