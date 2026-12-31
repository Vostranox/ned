-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Commits with colliding short hashes display seven digits but use full IDs for Git operations.
local t = ned.test
t.lua [[ ned.opt.git.gutter = false; ned.opt.git.diff_text = "git" ]]
local file = t.file("ambiguous/a.txt", "one\n")
local dir = file:match("^(.*)/a%.txt$")
local function git(...)
  local r = t.git.git(dir, ...)
  t.eq(r.code, 0, table.concat({ ... }, " ") .. ": " .. tostring(r.stderr))
  return (r.stdout:gsub("%s+$", ""))
end
git("init", "-q", "--template=", "-b", "main")
local function tree()
  git("add", "a.txt")
  return git("write-tree")
end
-- The message numbers make the short hashes collide.
local function commit(tree, parent, n, oid)
  local who = "Ann <ann@example.com> 1700000000 +0000"
  local text = ("tree %s\n%sauthor %s\ncommitter %s\n\nCommit %d\n"):format(
    tree, parent and ("parent " .. parent .. "\n") or "", who, who, n)
  t.eq(git("hash-object", "-t", "commit", "-w", t.file("commit.txt", text)), oid)
  return oid
end
local before = tree()
local parent = commit(before, nil, 17712, "3c6a65acac3eb48c505bc4a08b6d429c79e70b91")
commit(before, nil, 35430, "3c6a65ad2798f7a344b94fabfbc459392d630046")
t.file(file, "two\n")
local after = tree()
local child = commit(after, parent, 1985, "fe00ff7bc836fa5132f75b9ae672204512b6140b")
local twin = commit(after, parent, 23803, "fe00ff79b12c2d740f2036125c84ed674155e18c")
git("update-ref", "refs/heads/main", child)
git("update-ref", "refs/heads/twin", twin)
t.ok(t.git.git(dir, "ls-tree", child:sub(1, 7)).code ~= 0, "the short hash names no commit")

local function current()
  return t.lua "return ned.buffer.current().name"
end
local function wait(ready, what)
  for _ = 1, 150 do
    t.git.wait(100)
    t.settle()
    if ready() then return end
  end
  t.ok(false, what .. ": " .. tostring(t.echo()) .. "\n" .. t.screen())
end
local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end
local revision = "revision: ambiguous"
local function show(commit)
  t.open(file)
  run "git.show_commit"
  wait(function() return t.screen():find("Show commit", 1, true) end, "the commit prompt")
  t.type(commit)
  t.keys "RET"
  wait(function()
    local text = t.buffer(revision) or ""
    return text:find(commit, 1, true) and text:find("Parent: ", 1, true) and text:find("+two", 1, true)
  end, "the commit")
end
local function visit(line)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
    local b = ned.buffer.current()
    ned.view.current():set_selections({ b:text(0, b:len()):find(%q, 1, true) - 1 })
  ]]):format(revision, line))
  t.keys "RET"
end

show(child)
visit "+two"
local new = "a.txt @ " .. child:sub(1, 7)
wait(function() return current() == new end, "the new side")
t.eq(t.buffer(new), "two\n")
show(child)
visit "-one"
local old = "a.txt @ " .. parent:sub(1, 7)
wait(function() return current() == old end, "the old side")
t.eq(t.buffer(old), "one\n")

run "git.blob_next"
wait(function() return t.buffer(current()) == "two\n" and current() ~= "a.txt" end, "the next version")
run "git.blob_previous"
wait(function() return t.buffer(current()) == "one\n" end, "the version before")

show(twin)
visit "+two"
wait(function() return current() == new .. "<2>" end, "the other commit's version")

t.open(file)
run "git.log"
wait(function()
  local s = t.lua "local s = ned.picker.session(); return s and s.current"
  return s and s:sub(1, 7) == child:sub(1, 7)
end, "the log")
t.keys "RET"
wait(function() return (t.buffer(revision) or ""):find(child, 1, true) end, "its commit")
