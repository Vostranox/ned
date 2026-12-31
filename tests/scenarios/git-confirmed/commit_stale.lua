-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local head = r.git("rev-parse", "HEAD")
r.write("a.txt", "shown\n")
r.git("add", "a.txt")
r.write("b.txt", "unstaged\n")
r.open()
t.keys "C-x g"
r.idle()
t.ok(t.buffer("repo"):find("Staged changes (1)", 1, true))
t.keys "c"
r.shows "Extend"
r.git("switch", "-q", "-c", "other")
t.keys "e"
r.idle()
t.eq(r.git("rev-parse", "other"), head)
t.eq(r.git("show", ":a.txt"), "shown")
t.keys "g"
r.idle()
r.git("add", "b.txt")
t.keys "c e"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("diff", "--cached", "--name-only"), "a.txt\nb.txt")
