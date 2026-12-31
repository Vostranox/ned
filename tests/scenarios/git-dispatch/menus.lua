-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Import a subtree, list unmerged commits, stage an ignore rule and apply a hunk.
-- Create and clone repositories from the dispatch menu.
-- ext: git

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
local top = t.file("menus/README", "fixture\n"):match("^(.*)/README$")
local dir = top .. "/repo"

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, table.concat({ ... }, " ") .. ": " .. out.stderr)
  return (out.stdout:gsub("\n$", ""))
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the git buffers settle")
end

local function press(keys)
  t.keys(keys)
  settle()
end

local function eventually(check, what)
  for _ = 1, 100 do
    if check() then
      return
    end
    t.ok(t.git.wait(20000), "the repository settles")
    t.settle()
  end
  t.ok(check(), what)
end

local function within(seconds, check, what)
  for _ = 1, seconds * 10 do
    t.settle()
    if check() then
      return
    end
    t.proc.run("sleep", "0.1")
  end
  t.ok(check(), what)
end

local function answer(text)
  if text ~= "" then
    t.type(text)
    settle()
  end
  press "RET"
end

-- In special state on Adv360 the section's original apply key moves down.
local function apply()
  press "M-x"
  answer "git.apply"
end

local function read(path)
  local file = io.open(path, "rb")
  if not file then
    return nil
  end
  local text = file:read("a")
  file:close()
  return text
end

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function point_at(text, after)
  local buffer = t.buffer(current())
  local from = after and buffer:find(after, 1, true) or 1
  local at = buffer:find(text, from, true)
  t.ok(at, text .. " shows: " .. buffer)
  local line = buffer:sub(1, at):match(".*\n()") or 1
  t.lua(("ned.view.current():set_selections({ %d })"):format(line - 1))
end

t.git.git(top, "init", "-q", "-b", "main", "lib")
t.file("menus/lib/lib.c", "int lib;\n")
t.git.git(top .. "/lib", "add", ".")
t.git.git(top .. "/lib", "commit", "-q", "-m", "Lib")
t.git.git(top, "init", "-q", "-b", "main", "repo")
t.file("menus/repo/a.txt", "a1\n")
t.file("menus/repo/c.txt", "c1\n")
git("add", ".")
git("commit", "-q", "-m", "Base")
t.git.git(top, "clone", "-q", "--bare", "repo", "origin.git")

t.git.open(dir)
t.open(dir .. "/a.txt")
press "M-x git.status_dwim RET"

press "O"
press "i"
press "a"
answer "vendor/lib"
answer "../lib"
answer "main"
eventually(function()
  return read(dir .. "/vendor/lib/lib.c") == "int lib;\n"
end, "O i a added the subtree")
t.ok(git("log", "-1", "--format=%s"):find("Add 'vendor/lib/' from commit", 1, true), "in a commit of its own")

git("checkout", "-q", "-b", "topic")
t.file("menus/repo/t.txt", "t\n")
git("add", "t.txt")
git("commit", "-q", "-m", "Topic only")
local topic = git("rev-parse", "--short", "HEAD")
git("checkout", "-q", "main")
press "Y"
answer "topic"
answer "main"
eventually(function()
  return current() == "cherry: repo"
end, "Y shows the cherry buffer")
local cherries = t.buffer("cherry: repo")
t.ok(cherries:find("+ " .. topic .. " Topic only", 1, true), cherries)
press "q"

t.file("menus/repo/debug.log", "noise\n")
press "i"
press "t"
answer "*.log"
eventually(function()
  return read(dir .. "/.gitignore") == "*.log\n"
end, "i t wrote .gitignore")
eventually(function()
  return git("diff", "--cached", "--name-only") == ".gitignore"
end, "and staged it")
git("commit", "-q", "-m", "Ignore logs")

t.file("menus/repo/a.txt", "a3\n")
git("add", "a.txt")
settle()
press "M-4"
point_at("@@", "Staged changes")
apply()
t.ok(t.screen():find("is already in the working tree", 1, true), t.screen())
press "v"
press "y"
eventually(function() return git("diff", "HEAD", "--", "a.txt") == "" end, "reversed in the work tree")
press "M-4"
point_at("@@", "Staged changes")
apply()
eventually(function() return git("diff", "--", "a.txt") == "" end, "the staged patch applies again")
t.eq(read(dir .. "/a.txt"), "a3\n")
git("reset", "-q", "--hard")

t.file("menus/repo/c.txt", "c2\n")
git("commit", "-q", "-am", "Change c")
local change = git("rev-parse", "HEAD")
t.file("menus/repo/c.txt", "c1\n")
git("commit", "-q", "-am", "Revert c")
settle()
press "d"
press "c"
answer(change)
eventually(function()
  return current():find("^revision") ~= nil
end, "the revision buffer shows")
point_at("@@")
apply()
eventually(function()
  return read(dir .. "/c.txt") == "c2\n"
end, "a applied the hunk to the work tree")
t.eq(git("diff", "--cached", "--name-only"), "", "and to the work tree only")
press "q"
git("checkout", "--", "c.txt")

press "M-x git.status_dwim RET"

press "I"
answer "../fresh"
within(60, function()
  return current() == "fresh"
end, "I showed the new repository's status")
t.ok(read(top .. "/fresh/.git/HEAD") ~= nil, "git init made it")
press "q"

git("config", "clone.defaultRemoteName", "upstream")
press "C"
press "C"
press "p"
answer "../origin.git"
answer "../clone1"
within(30, function()
  return t.screen():find("pushDefault", 1, true) ~= nil
end, "the clone asks about remote.pushDefault: " .. t.screen())
press "n"
within(60, function()
  return current() == "clone1"
end, "C C showed the clone's status")
t.eq(read(top .. "/clone1/a.txt"), "a1\n", "C C cloned the repository")
t.eq(t.git.git(top .. "/clone1", "remote").stdout, "upstream\n", "the clone uses the configured remote")
