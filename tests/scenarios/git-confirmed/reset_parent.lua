-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua [[ ned.opt.prompt.layout = "list" ]]
local head = r.commit("New file", { extra = "committed\n" })
local index = r.git("write-tree")
r.open()

r.write("extra", "my edit\n")
r.run "git.reset_worktree"
r.answer("Reset worktree to", "main^")
r.shows "discarding unstaged changes in 1 file"
t.keys "n"
r.idle()
t.eq(r.read("extra"), "my edit\n")
r.git("restore", "extra")
r.run "git.reset_worktree"
r.shows "Reset worktree to"
t.type "main~"
t.settle()
t.keys "C-n RET"
r.idle()
t.eq(r.read("extra"), "committed\n", "a later explicit choice selects the tip")

r.run "git.reset_worktree"
r.shows "Reset worktree to"
t.type "mai"
t.settle()
t.keys "C-n TAB"
t.settle()
t.eq(t.lua("return ned.picker.session().input"), "main")
t.type "~"
t.settle()
t.keys "RET"
r.idle()
t.eq(r.read("extra"), nil)
t.eq(r.git("write-tree"), index)
t.eq(r.git("rev-parse", "HEAD"), head)
