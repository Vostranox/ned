-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A rebase todo list resolves HEAD in its own worktree even with a separate Git directory.
-- ext: git

local t = ned.test
t.lua [[ ned.opt.language.cc_program = "no-grammar-compiler" ]] -- Edit the todo list offline.
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")

local function insert_head(dir)
  local function git(...)
    local out = t.git.git(dir, ...)
    t.eq(out.code, 0, out.stderr)
    return (out.stdout:gsub("%s+$", ""))
  end
  t.open(dir .. "/a.txt")
  g.command("git.rebase_interactive")
  g.wait(function() return t.lua("return ned.buffer.current().name"):find("^git%-log%-select") end, "the first commit")
  g.wait(function()
    return t.lua [[
      local b = ned.buffer.current()
      local at = b:text(0, b:len()):find("Add helper", 1, true)
      if at then ned.view.current():set_selections({ at - 1 }) end
      return at ~= nil
    ]]
  end, "the log")
  t.keys "."
  g.wait(function() return t.lua "return ned.buffer.current().name" == "git-rebase-todo" end, "the todo list")
  g.command("git.rebase_insert")
  g.wait(function() return t.screen():find("Insert commit", 1, true) end, "the commit to insert")
  t.type "HEAD"
  t.keys "RET"
  local line = "\npick " .. git("log", "-1", "--format=%h %s") .. "\n"
  g.wait(function() return (t.buffer("git-rebase-todo") or ""):find(line, 1, true) end, "this work tree's HEAD")
  t.keys "C-c C-k"
  t.ok(t.git.wait(20000))
end

g.git("worktree", "add", "-q", "-b", "linked", "../linked")
local parent = assert(g.dir:gsub("\\", "/"):match("^(.*)/[^/]+$"))
local linked = parent .. "/linked"
t.file(linked .. "/linked.txt", "linked\n")
t.eq(t.git.git(linked, "add", "linked.txt").code, 0)
t.eq(t.git.git(linked, "commit", "-qm", "On linked").code, 0)
insert_head(linked)

local apart = parent .. "/apart"
t.eq(t.git.git(g.dir, "clone", "-q", "--separate-git-dir", apart .. ".store", ".", apart).code, 0)
t.file(apart .. "/apart.txt", "apart\n")
t.eq(t.git.git(apart, "add", "apart.txt").code, 0)
t.eq(t.git.git(apart, "commit", "-qm", "On apart").code, 0)
insert_head(apart)
