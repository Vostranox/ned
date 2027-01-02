-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Nested", { ["sub/leaf.txt"] = "leaf\n" })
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
-- Restoring even from HEAD can replace the hidden edit while both Git diffs are empty.
for _, rev in ipairs({ "HEAD", "other" }) do
  r.run "git.file_checkout"
  r.answer("Checkout file", "a.txt")
  r.answer("Checkout a.txt from revision", rev)
  r.shows "discarding uncommitted changes"
  t.keys "n"
  r.idle()
  t.eq(r.read("a.txt"), "hidden\n")
  t.eq(r.git("show", ":a.txt"), "a")
end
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

-- The leaf is still missing, but its parent has become a file since the question.
r.git("rm", "-q", "sub/leaf.txt")
r.git("restore", "--staged", "--", "sub/leaf.txt")
r.run "git.file_checkout"
r.answer("Checkout file", "sub/leaf.txt")
r.answer("Checkout sub/leaf.txt from revision", "HEAD")
r.shows "discarding uncommitted changes"
r.write("sub", "replacement\n")
t.keys "y"
r.echoes "sub changed since it was shown: nothing was checked out"
r.idle()
t.eq(r.read("sub"), "replacement\n")

-- Status and diff now hide the missing leaf, but a reset still removes its parent.
r.git("update-index", "--assume-unchanged", "sub/leaf.txt")
t.eq(r.git("diff", "--name-only", "HEAD", "--", "sub/leaf.txt"), "")
for _, reset in ipairs {
  { "git.reset_hard", "Hard reset main to" },
  { "git.reset_worktree", "Reset worktree to" },
} do
  r.run(reset[1])
  r.answer(reset[2], "HEAD")
  r.shows '"sub" — Reset'
  t.keys "n"
  r.idle()
  t.eq(r.read("sub"), "replacement\n")
end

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
