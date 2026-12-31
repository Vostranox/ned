-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]]
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
g.git("branch", "old", "HEAD~")
g.git("update-ref", "refs/remotes/origin/topic", "HEAD")
local plan = "pick " .. g.git("rev-parse", "--short", "HEAD") .. " Add helper\n"
t.open(t.file(g.dir .. "/.git/rebase-merge/git-rebase-todo", plan))
t.keys "y"
g.wait(function() return t.screen():find("Insert commit", 1, true) end, "Insert commit")
t.type "HEAD..HEAD"
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(t.buffer("git-rebase-todo"), plan, "An empty range inserts nothing")

for _, name in ipairs { "origin/topic", "HEAD", "oldd", "old" } do
  t.keys "u"
  g.wait(function() return t.screen():find("Update full ref", 1, true) end, "Update full ref")
  t.type(name)
  t.keys "RET"
  t.ok(t.git.wait(20000))
  local expected = name == "old" and plan .. "update-ref refs/heads/old\n" or plan
  t.eq(t.buffer("git-rebase-todo"), expected, name)
end
