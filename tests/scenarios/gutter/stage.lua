-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

-- Staging takes the buffer's hunk. Reverting restores the index version as one undoable edit.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("staging")

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return out.stdout
end

local function bars()
  return t.lua [[
    local b = ned.buffer.current()
    local out = {}
    for _, d in ipairs(ned.decor.namespace("git-gutter"):get(b)) do
      if d.data then out[#out + 1] = tostring(b:line_col(d.from).line) end
    end
    return table.concat(out, " ")
  ]]
end

local function expect_bars(expected, what)
  for _ = 1, 100 do
    if bars() == expected then break end
    t.git.wait(50)
  end
  t.eq(bars(), expected, what)
end

local function go(n)
  t.lua(("local b = ned.buffer.current(); ned.view.current():set_selections({ b:pos({ line = %d }) })"):format(n))
end

local function last_lines()
  return t.screen():match("([^\n]*\n[^\n]*)\n?$") or ""
end

local function wait_until(done)
  for _ = 1, 200 do
    if done() then return end
    t.git.wait(25)
  end
end

local function asks(question)
  local prompt = question .. " (y or n)"
  wait_until(function() return last_lines():find(prompt, 1, true) end)
  local messages = (t.buffer("Messages") or ""):sub(-400)
  t.ok(last_lines():find(prompt, 1, true),
    "the echo area asks " .. question .. ": " .. last_lines() .. "\nMessages: " .. messages)
end

local function says(message, repeating)
  if repeating then
    message = message .. " [Repeat with *, ,, ., R, S, [, ], n, t, u, {, }]"
  end
  wait_until(function() return t.echo() == message end)
  t.expect_echo(message)
end

local function read(name)
  local file = assert(io.open(dir .. "/" .. name, "rb"))
  local text = file:read("a")
  file:close()
  return text
end

t.open(dir .. "/b.py")
expect_bars("2 6", "both of b.py's changes against HEAD carry bars")

go(4)
local staged = git("diff", "--cached")
t.keys "C-x v u"
says "Nothing staged here"
t.eq(git("diff", "--cached"), staged, "an unchanged line leaves the preceding hunk alone")
t.eq(t.lua "return ned.buffer.current():line_col(ned.view.current():selections()[1].head).line", 4)

go(2)
t.keys "C-x v S"
says "The hunk at point is staged already"

go(6)
t.keys "C-x v S"
says("Hunk staged", true)
t.ok(t.git.wait(20000), "the stage settles")
t.eq(git("diff", "--", "b.py"), "", "nothing of b.py is left unstaged")
t.ok(git("diff", "--cached", "--", "b.py"):find("+    return 20", 1, true), "the second hunk is staged")
t.eq(read("b.py"), "def f():\n    return 10\n\n\ndef g():\n    return 20\n", "the work tree keeps both changes")
expect_bars("2 6", "the bars stay: the gutter compares with HEAD")
t.keys "."
t.eq(t.echo(), "Repeat with ,, ., [, ]", "after a move only the moves repeat")
t.keys ","
t.eq(t.lua "return ned.buffer.current():line_col(ned.view.current():selections()[1].head).line", 6,
  ", goes back to the second hunk")
t.keys "C-x v n"
asks("Discard staged hunk in b.py?")
t.keys "n"
says "Revert canceled"
t.eq(read("b.py"), "def f():\n    return 10\n\n\ndef g():\n    return 20\n", "a staged hunk is not reverted")

t.open(dir .. "/a.txt")
expect_bars("3 30", "a.txt's two hunks")
t.lua [[ ned.buffer.current():insert({ line = 11 }, "unsaved\n") ]]
expect_bars("3 11 31", "the unsaved line is a hunk")
go(11)
-- t.git.wait advances the clock while Git and saves run. Replay keeps the
-- command in the foreground so answering its prompts preserves the repeat.
t.replay "C-x v S"
asks("a.txt has unsaved changes; stage the hunk as the buffer shows it?")
t.keys "y"
says("Hunk staged", true)
t.ok(t.git.wait(20000), "the stage settles")
local cached = git("diff", "--cached", "--", "a.txt")
t.ok(cached:find("+unsaved", 1, true), "the unsaved line is staged")
t.ok(not cached:find("line 3 changed", 1, true), "only that hunk is staged")
t.lua "assert(ned.buffer.current().modified, 'staging saves nothing')"

t.keys "M-x git.file_stage RET"
asks("a.txt has unsaved changes; stage the saved file?")
t.keys "n"
says "Not staged"
t.eq(git("diff", "--cached", "--", "a.txt"), cached, "the staged unsaved hunk is still in the index")

go(31)
t.replay "C-x v n"
asks("Buffer a.txt modified; save it?")
t.keys "y"
asks("Revert current hunk in a.txt?")
t.keys "y"
says("Hunk reverted", true)
t.lua "assert(not ned.buffer.current().modified, 'the revert saved the buffer')"
t.eq(t.lua "return ned.buffer.current():line(31)", "line 30", "line 30 is HEAD's again")
t.ok(read("a.txt"):find("\nline 30\n", 1, true), "the file holds HEAD's line")
expect_bars("3 11", "the reverted hunk's bar is gone")

go(3)
t.keys "C-x v n"
asks("Revert current hunk in a.txt?")
t.keys "n"
says "Revert canceled"
t.eq(t.lua "return ned.buffer.current():line(3)", "line 3 changed", "nothing reverted")
t.lua "ned.buffer.current():undo()"
t.eq(t.lua "return ned.buffer.current():line(31)", "line 30 changed", "undo brings the reverted lines back")

local h = dofile(t.root() .. "/tests/scenarios/gutter/support/line_ends.lua")
local repo, path = h.repository("cleanup", "old  \n")
h.edit(path, "new\n")
t.open(path)
h.expect_bars(repo, "1", "one working change")
h.revert(1, path)
t.eq(h.read(path), "old\n", "saving the revert trimmed the index line")
t.lua "ned.buffer.current():undo()"
t.eq(t.lua "return ned.buffer.current():text()", "new\n", "one undo restores the working text")
