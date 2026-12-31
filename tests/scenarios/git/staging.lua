-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Staging, unstaging, discarding and reversing change the intended lines in the index or worktree.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")

local function current()
  return t.lua "return ned.buffer.current().name"
end

local function line()
  return t.lua [[
    local b, v = ned.buffer.current(), ned.view.current()
    return b:line(b:line_col(v:selections()[1].head).line)
  ]]
end

local function at(text, nth)
  local s = "\n" .. t.buffer("demo")
  local from, found = 1, nil
  for _ = 1, nth or 1 do
    found = s:find("\n" .. text .. "\n", from, true)
    t.ok(found, "no line " .. text)
    from = found + 1
  end
  return found - 1
end

local function go(text, nth)
  t.lua(("ned.view.current():set_selections({%d})"):format(at(text, nth)))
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
  local messages = (t.buffer("Messages") or ""):sub(-400)
  t.ok(
    last:find(question .. " (y or n)", 1, true),
    "the echo area asks " .. question .. ": " .. last .. "\nMessages: " .. messages
  )
end

local function read(name)
  local file = assert(io.open(dir .. "/" .. name, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

-- Windows cannot delete the file while this handle is open.
local function exists(name)
  local file = io.open(dir .. "/" .. name, "rb")
  if file then
    file:close()
  end
  return file ~= nil
end

t.keys "M-x git.status_dwim RET"
settle()
t.keys "M-4"
settle()

go "@@ -1,6 +1,6 @@"
t.keys "s"
settle()
local cached = git("diff", "--cached", "a.txt")
t.ok(cached:find("+line 3 changed", 1, true) and not cached:find("line 30 changed", 1, true), cached)
t.eq(line(), "@@ -27,7 +27,7 @@ line 26", "point moves to the next hunk")

go("modified   a.txt", 2)
t.keys "TAB"
settle()
go "@@ -1,6 +1,6 @@"
t.keys "u"
settle()
t.eq(staged(), "b.py\n")

go "@@ -1,6 +1,6 @@"
local from = at("-line 3")
t.lua(("ned.view.current():set_selections({{head = %d, mark = %d}}, {region = 'active'})"):format(from + 8, from))
t.keys "s"
settle()
cached = git("diff", "--cached", "a.txt")
t.ok(cached:find("\n-line 3\n", 1, true) and not cached:find("+line 3 changed", 1, true), cached)

t.keys "U"
asks "Unstage all changes?"
t.keys "n"
settle()
t.eq(staged(), "a.txt\nb.py\n")
t.keys "U"
asks "Unstage all changes?"
t.keys "y"
settle()
t.eq(staged(), "")

go "modified   b.py"
t.keys "s"
settle()
t.eq(staged(), "b.py\n")
t.eq(git("diff", "--name-only"), "a.txt\n", "b.py has no unstaged change left")
go("modified   b.py")
t.keys "u"
settle()
t.eq(staged(), "")

go "new.txt"
t.keys "s"
settle()
t.eq(staged(), "new.txt\n")
go "Untracked files (1)"
t.keys "s"
settle()
t.eq(staged(), "new.txt\ntmpdir/one\ntmpdir/two\n")

t.keys "S"
asks "Stage all changes?"
t.keys "y"
settle()
t.eq(staged(), "a.txt\nb.py\nnew.txt\ntmpdir/one\ntmpdir/two\n")

t.keys "U"
settle()
t.eq(staged(), "")

go "@@ -27,7 +27,7 @@ line 26"
t.keys "k"
asks "Discard hunk?"
t.keys "y"
settle()
t.ok(read("a.txt"):find("\nline 30\n", 1, true), "the hunk is discarded")
t.ok(read("a.txt"):find("line 3 changed", 1, true), "the other hunk stays")

go "modified   a.txt"
t.keys "k"
asks 'Discard unstaged changes in "a.txt"?'
t.keys "y"
settle()
t.eq(git("diff", "--name-only"), "b.py\n")

go "modified   b.py"
t.keys "s"
settle()
go "@@ -1,6 +1,6 @@"
t.keys "s"
t.ok(tostring(t.echo()):find("Already staged", 1, true), tostring(t.echo()))
t.keys "v"
asks "Reverse hunk?"
t.keys "y"
settle()
local reversed = read("b.py")
t.ok(reversed:find("return 1\n", 1, true) and reversed:find("return 2\n", 1, true), reversed)
t.ok(git("diff", "--cached", "b.py"):find("+    return 10", 1, true), "the index keeps the change")
go("modified   b.py")
t.keys "v"
t.ok(tostring(t.echo()):find("Cannot reverse unstaged changes", 1, true), tostring(t.echo()))

t.keys "U"
asks "Unstage all changes?"
t.keys "y"
settle()
go "new.txt"
t.keys "k"
asks 'Delete "new.txt"?'
t.keys "n"
settle()
t.ok(exists "new.txt", "no keeps the file")
t.keys "k"
asks 'Delete "new.txt"?'
t.keys "y"
settle()
t.ok(not exists "new.txt", "yes deletes it")
t.eq(current(), "demo")
