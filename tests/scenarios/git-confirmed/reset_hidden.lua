-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "other")
r.commit("Change a", { ["a.txt"] = "other\n" })
r.git("switch", "-q", "main")
r.git("update-index", "--assume-unchanged", "a.txt")
r.write("a.txt", "hidden\n")
t.eq(r.git("status", "--porcelain"), "")
r.open()
r.run "git.reset_worktree"
r.answer("Reset worktree", "other")
r.shows '"a.txt"'
t.keys "n"
r.idle()
t.eq(r.read("a.txt"), "hidden\n")
r.git("update-index", "--no-assume-unchanged", "a.txt")
r.git("add", "a.txt")
r.write("a.txt", "other\n")
t.eq(r.git("diff", "--name-only", "other", "--"), "")
r.run "git.reset_worktree"
r.answer("Reset worktree", "other")
r.idle()
t.ok(not t.screen():find("(y or n)", 1, true), "disk already matches the target")
t.eq(r.git("show", ":a.txt"), "hidden")
r.write("b.txt", "changed\n")
r.run "git.reset_worktree"
r.answer("Reset worktree", "other")
r.shows '"b.txt"'
t.ok(not t.screen():find('"a.txt"', 1, true))
t.keys "n"
r.idle()
t.eq(r.read("b.txt"), "changed\n")

r.git("restore", "--source", "HEAD", "--staged", "--worktree", ".")
r.git("config", "core.autocrlf", "true")
r.write("b.txt", "b\r\n")
r.run "git.reset_hard"
r.answer("Hard reset main to", "HEAD")
r.idle()
t.ok(not t.screen():find("(y or n)", 1, true), "the CRLF bytes already match the checkout")
t.eq(r.read("b.txt"), "b\r\n")

local super = t.git.fixture("super")
r.write("sub/README", "local work\n", super)
t.open(super .. "/README")
r.idle()
r.run "git.reset_hard"
r.answer("Hard reset main to", "HEAD")
r.idle()
t.ok(not t.screen():find("(y or n)", 1, true), "a normal reset leaves a dirty submodule alone")
t.eq(r.read("sub/README", super), "local work\n")
r.git_in(super, "config", "submodule.recurse", "true")
r.run "git.reset_hard"
r.answer("Hard reset main to", "HEAD")
r.shows '"sub" — Reset'
r.write("sub/README", "later work\n", super)
t.keys "y"
r.echoes "sub changed meanwhile: nothing was reset"
r.idle()
t.eq(r.read("sub/README", super), "later work\n")
t.eq(r.git_in(super, "-C", "sub", "show", ":README"), "sub")

-- Leave the working bytes unchanged and replace only the staged version.
r.git_in(super, "-C", "sub", "add", "README")
r.write("sub/README", "working\n", super)
r.run "git.reset_hard"
r.answer("Hard reset main to", "HEAD")
r.shows '"sub" — Reset'
r.write("sub/README", "new stage\n", super)
r.git_in(super, "-C", "sub", "add", "README")
r.write("sub/README", "working\n", super)
t.keys "y"
r.echoes "sub changed meanwhile: nothing was reset"
r.idle()
t.eq(r.git_in(super, "-C", "sub", "show", ":README"), "new stage")
t.eq(r.read("sub/README", super), "working\n")

r.run "git.reset_hard"
r.answer("Hard reset main to", "HEAD")
r.shows '"sub" — Reset'
t.keys "y"
r.idle()
t.eq(r.git_in(super, "-C", "sub", "show", ":README"), "sub")
t.eq(r.read("sub/README", super), "sub\n")
