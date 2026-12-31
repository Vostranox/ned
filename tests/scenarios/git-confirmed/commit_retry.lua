-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A lock holder can publish conflicts after commit --all first checked the index.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("Topic", { ["a.txt"] = "topic\n" })
r.git("switch", "-q", "main")
local head = r.commit("Main", { ["a.txt"] = "main\n" })
t.eq(t.git.git(r.dir, "merge", "-q", "topic").code, 1)
local index, file, stages = r.read(".git/index"), r.read("a.txt"), r.git("ls-files", "-u")
r.git("merge", "--abort")
r.write("b.txt", "work\n")
r.open()
t.keys "C-x g"
r.idle()
t.git.lock(r.dir)
t.keys "c - a c"
t.ok(t.git.busy(10000), "commit waits for the other writer")
r.write("a.txt", file)
r.write(".git/index", index)
t.git.unlock(r.dir)
r.echoes "Git status changed meanwhile: nothing was committed"
r.idle()
t.eq(r.git("rev-parse", "HEAD"), head)
t.eq(r.git("ls-files", "-u"), stages)
t.eq(r.read("a.txt"), file)
t.eq(t.buffer("COMMIT_EDITMSG"), nil, "the retry stopped before the editor opened")
