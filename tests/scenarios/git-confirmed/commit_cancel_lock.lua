-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local head = r.git("rev-parse", "HEAD")
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.open()
t.git.lock(r.dir)
r.run "git.commit_extend"
t.ok(t.git.busy(10000))
t.keys "C-g"
t.settle()
t.git.unlock(r.dir)
r.idle()
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("show", ":a.txt"), "staged")

r.run "git.file_delete"
r.shows "Delete README?"
t.git.lock(r.dir)
t.keys "y"
t.ok(t.git.busy(10000))
t.keys "C-g"
t.settle()
t.git.unlock(r.dir)
r.idle()
t.eq(r.read("README"), "readme\n")
t.eq(r.git("show", ":README"), "readme")
t.eq(r.git("diff", "--cached", "--name-only"), "a.txt")
