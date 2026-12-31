-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Status actions on regions apply only to the selected lines, hunks or files.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")

local function at(text, nth)
  local s = "\n" .. t.buffer("demo")
  local from, found = 1, nil
  for _ = 1, nth or 1 do
    found = s:find("\n" .. text .. "\n", from, true)
    t.ok(found, "no line " .. text .. " in\n" .. s)
    from = found + 1
  end
  return found - 1
end

local function go(text, nth)
  t.lua(("ned.view.current():set_selections({%d})"):format(at(text, nth)))
end

local function region(mark, head)
  t.lua(("ned.view.current():set_selections({{head = %d, mark = %d}}, {region = 'active'})"):format(head, mark))
end

local function line_region(text, nth)
  local from = at(text, nth)
  region(from, from + #text + 1)
end

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

local function staged()
  return git("diff", "--cached", "--name-only")
end

local function settle()
  t.ok(t.git.wait(20000), "the repository and the status settle")
end

-- Git may need fresh status or diff data before it can ask the question.
local function asks(question)
  settle()
  local last = t.screen():match("([^\n]*)\n?$") or ""
  t.ok(last:find(question .. " (y or n)", 1, true), "the echo area asks " .. question .. ": " .. last)
end

local function read(name)
  local file = assert(io.open(dir .. "/" .. name, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

t.keys "M-x git.status_dwim RET"
settle()
t.keys "M-4"
settle()

region(at("@@ -1,6 +1,6 @@"), at("@@ -27,7 +27,7 @@ line 26") + 3)
t.keys "k"
asks "Discard 2 hunks from a.txt?"
t.keys "n"
settle()
t.ok(read("a.txt"):find("line 3 changed", 1, true) and read("a.txt"):find("line 30 changed", 1, true))

t.keys "M-2"
settle()
region(at("modified   a.txt"), at("modified   b.py") + 3)
t.keys "k"
asks "Discard unstaged changes in 2 files?"
t.keys "n"
settle()
t.keys "M-4"
settle()

line_region "+line 30 changed"
t.keys "k"
asks "Discard region?"
t.keys "y"
settle()
local a = read("a.txt")
t.ok(not a:find("line 30", 1, true) and a:find("line 3 changed", 1, true), a)

go "@@ -1,6 +1,6 @@"
t.keys "s"
settle()
t.keys "M-4"
settle()
line_region "-line 3"
t.keys "u"
settle()
local cached = git("diff", "--cached", "a.txt")
t.ok(cached:find("+line 3 changed", 1, true) and not cached:find("\n-line 3\n", 1, true), cached)

line_region "+    return 10"
t.keys "v"
asks "Reverse region?"
t.keys "y"
settle()
t.ok(not read("b.py"):find("return 10", 1, true), read("b.py"))
t.ok(git("diff", "--cached", "b.py"):find("+    return 10", 1, true), "the index keeps it")

t.keys "M-1"
settle()
go "Staged changes (2)"
t.keys "v"
asks "Reverse 2 files?"
t.keys "n"
settle()
t.keys "k"
asks "Discard staged changes in 2 files?"
t.keys "n"
settle()
t.eq(staged(), "a.txt\nb.py\n", "no keeps them")
t.keys "u"
asks "Unstage all changes?"
t.keys "y"
settle()
t.eq(staged(), "")

t.keys "M-2"
settle()
go "new.txt"
t.keys "M-x"
t.type "git.stage_intent_to_add"
t.keys "RET"
settle()
t.ok(git("status", "--porcelain"):find(" A new.txt", 1, true), git("status", "--porcelain"))
go "modified   new.txt"
t.keys "u"
settle()
t.ok(git("status", "--porcelain"):find("?? new.txt", 1, true), git("status", "--porcelain"))

region(at("new.txt"), at("tmpdir/") + 2)
t.keys "s"
settle()
t.eq(staged(), "new.txt\ntmpdir/one\ntmpdir/two\n")

t.keys "U"
asks "Unstage all changes?"
t.keys "y"
settle()
t.eq(staged(), "")
t.keys "M-x"
t.type "git.stage_all_untracked"
t.keys "RET"
settle()
t.eq(staged(), "a.txt\nb.py\nnew.txt\ntmpdir/one\ntmpdir/two\n")
