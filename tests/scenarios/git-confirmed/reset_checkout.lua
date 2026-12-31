-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(r.dir))
r.commit("Target", { ["a.txt"] = "x\n" })
r.write(".git/info/attributes", "a.txt filter=swap\nb.txt text eol=crlf\n")
r.git("config", "filter.swap.clean", "tr xy yx")
r.git("config", "filter.swap.smudge", "tr xy yx")
r.write("a.txt", "staged\n")
r.write("b.txt", "staged\n")
r.git("add", "a.txt", "b.txt")
local index = r.git("write-tree")
r.write("a.txt", "x\n")
r.write("b.txt", "b\r\n")
r.open()

local function reset()
  r.run "git.reset_worktree"
  r.answer("Reset worktree", "HEAD")
  r.shows '"a.txt"'
end

-- Only a matches the stored blob. Only b matches what restore will write.
reset()
t.ok(not t.screen():find('"b.txt"', 1, true), "the CRLF checkout is already on disk")
t.keys "n"
r.idle()
t.eq(r.read("a.txt"), "x\n")
t.eq(r.read("b.txt"), "b\r\n")

reset()
r.write("b.txt", "b\n")
t.keys "y"
r.echoes "b.txt changed meanwhile: nothing was reset"
r.idle()
t.eq(r.read("a.txt"), "x\n")
t.eq(r.read("b.txt"), "b\n")

reset()
r.shows '"b.txt"'
t.keys "y"
r.idle()
t.eq(r.read("a.txt"), "y\n")
t.eq(r.read("b.txt"), "b\r\n")
t.eq(r.git("write-tree"), index)
