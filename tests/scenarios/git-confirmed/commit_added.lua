-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local head = r.git("rev-parse", "HEAD")
r.write("a.txt", "working\n")
r.write("later", "untracked\n")
r.open()
r.run "git.commit_create"
r.shows "Commit all changes to tracked files?"
r.git("add", "later")
t.keys "y"
r.idle()
t.eq(t.buffer("COMMIT_EDITMSG"), nil)
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("diff", "--cached", "--name-only"), "later")
