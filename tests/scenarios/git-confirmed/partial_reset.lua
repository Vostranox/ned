-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("a.txt", "index only\n")
r.git("add", "a.txt")
r.write("a.txt", "on disk\n")
local index = r.git("write-tree")
r.open()
r.run "git.reset_index"
r.answer("Reset index", "HEAD")
r.idle()
t.eq(r.git("write-tree"), r.git("rev-parse", "HEAD^{tree}"))
t.eq(r.git("rev-parse", "refs/wip/partial/main^2^{tree}"), index)
t.eq(r.read("a.txt"), "on disk\n")
t.eq(r.git("stash", "list"), "")
