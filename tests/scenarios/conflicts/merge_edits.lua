-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The merge view updates conflict counts, navigation and highlighting after manual edits and undo.
-- ext: git, proc, clip

local t = ned.test
t.scheme "ned-adv360"
t.resize(120, 60)
t.ext("clip", "install")
local dir = t.git.fixture("staging")
local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end
git("stash", "push", "-q", "-u")
git("config", "merge.conflictStyle", "merge")
git("checkout", "-q", "-b", "topic")
local lines = {}
for n = 1, 16 do
  lines[n] = "line " .. n
end
for _, n in ipairs { 2, 8, 14 } do
  lines[n] = ("line %d on topic"):format(n)
end
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
git("add", "a.txt")
git("commit", "-q", "-m", "Topic")
git("checkout", "-q", "main")
for _, n in ipairs { 2, 8, 14 } do
  lines[n] = ("line %d on main"):format(n)
end
t.file(dir .. "/a.txt", table.concat(lines, "\n") .. "\n")
git("commit", "-q", "-a", "-m", "Main")
t.eq(t.git.git(dir, "merge", "topic").code, 1, "the merge stops on the conflicts")
t.eq(git("diff", "--name-only", "--diff-filter=U"), "a.txt\n", "only a.txt is unmerged")

local function wait_for(ready, what)
  for _ = 1, 300 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function names()
  return t.lua [[
    local out = {}
    for _, w in ipairs(ned.window.list()) do
      out[#out + 1] = w.buffer.name
    end
    return table.concat(out, "|")
  ]]
end

local function select(name)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then
        w:select()
      end
    end
  ]]):format(name))
end

local function line_in(name)
  return tonumber(t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then
        return w.buffer:line_col(w:selections()[1].head).line
      end
    end
  ]]):format(name)))
end

local function lines_at()
  return ("%d %d %d"):format(line_in("a.txt @ ours"), line_in("a.txt @ theirs"), line_in("a.txt"))
end

local function file()
  return t.buffer("a.txt") or ""
end

local function to_line(line)
  select("a.txt")
  t.lua(([[ local b = ned.buffer.current(); ned.window.current():set_selections { b:pos { line = %d } } ]])
    :format(line))
end

local function region(from, to)
  select("a.txt")
  t.lua(([[
    local b = ned.buffer.current()
    ned.window.current():set_selections({ { mark = b:pos { line = %d }, head = b:pos { line = %d } } },
      { region = "active" })
  ]]):format(from, to))
end

local function tinted(name)
  return t.lua(([[
    local b = ned.buffer.get(%q)
    local out = {}
    for _, d in ipairs(ned.decor.namespace("conflict-merge"):get(b)) do
      out[#out + 1] = b:line_col(d.from).line
    end
    table.sort(out)
    return table.concat(out, " ")
  ]]):format(name))
end

local function conflict(n)
  return ("<<<<<<< HEAD\nline %d on main\n=======\nline %d on topic\n>>>>>>> topic\n"):format(n, n)
end

local merged = {}
for n = 1, 16 do
  merged[n] = (n == 2 or n == 8 or n == 14) and conflict(n) or ("line %d\n"):format(n)
end
merged = table.concat(merged)

t.open(dir .. "/a.txt")
wait_for(function() return t.screen():find("── ours (HEAD) ─", 1, true) ~= nil end, "the conflict mode")
t.keys "m ="
wait_for(function() return names() == "a.txt @ ours|a.txt @ theirs|a.txt" end, "the merge view")
t.eq(lines_at(), "2 2 2", "on the first conflict")
t.eq(file(), merged, "as git's merge left it")
t.eq(tinted("a.txt @ ours"), "2 8 14", "ours's changes tinted")

region(2, 7)
t.keys "w"
t.keys "t"
t.type "line 2 by hand\n"
t.keys "ESC"
wait_for(function() return file():find("line 1\nline 2 by hand\nline 3\n", 1, true) ~= nil end, "the hand edit")
wait_for(function() return tinted("a.txt @ ours") == "8 14" end, "the resolved conflict's tint gone")
t.eq(tinted("a.txt @ theirs"), "8 14", "in both panes")
to_line(1)
t.keys ","
t.eq(lines_at(), "8 8 8", "the conflict resolved by hand skipped")
t.expect_echo("Conflict 1 of 2")
t.keys ","
t.eq(lines_at(), "14 14 18", "the last")
t.expect_echo("Conflict 2 of 2")
t.keys ","
t.expect_echo("No later conflict")
t.keys "."
t.eq(lines_at(), "8 8 8")
t.keys "."
t.expect_echo("No earlier conflict")
t.eq(lines_at(), "8 8 8", "never back to the resolved one")
select("a.txt @ ours")
t.keys "."
t.expect_echo("No earlier conflict")
t.eq(lines_at(), "8 8 8", "from a pane too")

t.lua [[ local b = ned.buffer.current(); ned.window.current():set_selections { b:pos { line = 2 } } ]]
t.keys "C"
wait_for(function() return file():find("line 1\nline 2 on main\nline 3\n", 1, true) ~= nil end, "ours taken")
t.expect_echo("Ours in the file")

select("a.txt")
for _ = 1, 20 do
  if file():find("line 1\n" .. conflict(2), 1, true) then
    break
  end
  t.keys "b"
end
t.ok(file():find("line 1\n" .. conflict(2) .. "line 3\n", 1, true), "undone:\n" .. file())
wait_for(function() return tinted("a.txt @ ours") == "2 8 14" end, "its tint back")
to_line(1)
t.keys ","
t.eq(lines_at(), "2 2 2", "the first again")
t.expect_echo("Conflict 1 of 3")

region(2, 7)
t.keys "w"
t.keys "t"
t.type "line 2 by hand\n"
t.keys "ESC"
wait_for(function() return tinted("a.txt @ ours") == "8 14" end, "resolved by hand again")
t.keys "M-x"
t.type "buffer.revert"
t.keys "RET"
t.settle()
t.ok(t.screen():find("Discard edits and reread", 1, true), "the revert asks")
t.keys "y"
wait_for(function() return file() == merged end, "the file read again")
wait_for(function() return tinted("a.txt @ ours") == "2 8 14" end, "its tint back after the revert")
to_line(1)
t.keys ","
t.eq(lines_at(), "2 2 2", "open again")
t.expect_echo("Conflict 1 of 3")

t.ext("clip", "copy_elsewhere", "pasted\n")
region(12, 27)
t.keys "u"
wait_for(function() return file():find("line 7\npasted\nline 15\n", 1, true) ~= nil end, "the paste")
wait_for(function() return tinted("a.txt @ ours") == "2" end, "both tints gone")
to_line(1)
t.keys ","
t.expect_echo("Conflict 1 of 1")
t.keys ","
t.expect_echo("No later conflict")
t.eq(lines_at(), "2 2 2")
select("a.txt")
t.keys "b"
t.ok(file():find("line 7\n" .. conflict(8) .. "line 9\nline 10\nline 11\nline 12\nline 13\n" .. conflict(14), 1,
  true), "the paste undone:\n" .. file())
to_line(7)
t.keys ","
t.eq(lines_at(), "8 8 12", "each back in its place")
t.expect_echo("Conflict 2 of 3")
t.keys ","
t.eq(lines_at(), "14 14 22")
t.expect_echo("Conflict 3 of 3")

to_line(1)
t.keys "t"
t.type "new 1\nnew 2\n"
t.keys "ESC"
select("a.txt @ ours")
t.lua [[ local b = ned.buffer.current(); ned.window.current():set_selections { b:pos { line = 8 } } ]]
t.keys "C"
wait_for(function() return file():find("line 7\nline 8 on main\nline 9\n", 1, true) ~= nil end, "ours taken")
t.eq(file(), "new 1\nnew 2\nline 1\n" .. conflict(2) .. "line 3\nline 4\nline 5\nline 6\nline 7\nline 8 on main\n"
  .. "line 9\nline 10\nline 11\nline 12\nline 13\n" .. conflict(14) .. "line 15\nline 16\n", "the second alone resolved")
wait_for(function() return tinted("a.txt @ ours") == "2 14" end, "its tint gone")
t.keys ","
t.eq(lines_at(), "14 14 20", "the next open one")
t.expect_echo("Conflict 2 of 2")

t.keys "C"
wait_for(function() return file():find("line 13\nline 14 on main\nline 15\n", 1, true) ~= nil end, "ours taken")
to_line(6)
t.keys "x"
wait_for(function() return tinted("a.txt @ ours") == "" end, "the broken conflict's tint gone")
t.keys ","
t.expect_echo("No more conflicts")
t.ok(not t.screen():find("stage it?", 1, true), "a stray marker left: nothing to stage yet")
t.keys "b"
wait_for(function() return tinted("a.txt @ ours") == "2" end, "its tint back")
t.keys "."
t.eq(lines_at(), "2 2 4", "the conflict open again")
t.expect_echo("Conflict 1 of 1")

select("a.txt @ ours")
t.keys "q"
wait_for(function() return names() == "a.txt" end, "the view closed")
t.keys "m ="
wait_for(function() return names() == "a.txt @ ours|a.txt @ theirs|a.txt" end, "the view again")
t.eq(tinted("a.txt @ ours"), "2", "the open conflict's change alone")
t.eq(tinted("a.txt @ theirs"), "2", "in both panes")
