-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
local old, new = r.top .. "/old", r.top .. "/moved"
r.git("worktree", "add", "-qb", "recipes", old)
r.write("draft", "soup\n", old)
r.open()
r.run "git.worktree_list"
r.idle()
local list = t.lua "return ned.buffer.current().name"
local function listed(dir)
  return t.buffer(list):gsub("\\", "/"):find(dir, 1, true)
end
t.ok(listed(old), "the main checkout lists the linked checkout")
t.git.open(old)
t.open(old .. "/README")
t.keys "C-x g"
r.idle()
t.keys "$"
r.idle()
t.keys "q"
r.idle()
r.move_worktree(old, new)
r.eventually(function() return r.read("draft", new) == "soup\n" end, "the checkout moves")
r.eventually(function() return t.lua("return ned.buffer.current().name") == "moved" end, "status follows")
r.eventually(function() return listed(new) and not listed(old) end, "the open list replaces the old directory")
r.idle()
r.git("worktree", "add", "-qb", "lists", old)
r.write("draft", "shopping\n", old)
t.keys "s"
r.idle()
t.eq(r.git_in(old, "ls-files", "--", "draft"), "")
t.eq(r.git_in(new, "show", ":draft"), "soup")

r.run "git.run_git"
r.answer("Git subcommand", "rev-parse --verify refs/heads/missing")
r.eventually(function() return (t.buffer("moved") or ""):find("GitError!", 1, true) end, "the status reports failure")
t.keys "$"
r.eventually(function()
  local log = t.buffer("process: moved") or ""
  return log:find("worktree move", 1, true) and log:find("refs/heads/missing", 1, true)
end, "the process buffer includes both the move and the failure")
