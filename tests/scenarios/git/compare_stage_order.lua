-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Only visible comparisons start index writes, and writes to the same entry run one at a time.
local t = ned.test
local hook = [[
marks=$(dirname "$0")
case " $* " in
  *" hash-object -w "*) ;;
  *) exit 0 ;;
esac
mv "$marks/hold" "$marks/held" 2>/dev/null || exit 0
while test -f "$marks/held"; do sleep 0.02; done
]]
local script = t.file("held-hash", hook)
local marks = script:match("^(.*)[/\\]")
local program = t.proc.script(script, "before_git")
local s = dofile(t.root() .. "/tests/data/git/staging.lua")
local g, side, copy = s.g, s.side, s.copy
t.lua(("ned.opt.git.program = %q"):format(program))

local function release()
  assert(os.remove(marks .. "/held"))
end

local function insert_held(line)
  assert(io.open(marks .. "/hold", "w")):close()
  s.insert(line)
  for _ = 1, 500 do
    local file = io.open(marks .. "/held")
    if file then return file:close() end
    t.git.wait(20)
  end
  t.ok(false, "git did not get to hash-object")
end

local function finish()
  g.command "compare.end"
  t.eq(t.buffer(side), nil, "the end of the comparison")
end

for _, waiting in ipairs { false, true } do
  s.compare()
  insert_held "older"
  if waiting then s.insert "still waiting" end
  local older = t.buffer(side)
  finish()
  s.compare()
  s.insert "newer"
  local newer = t.buffer(side)
  t.git.wait(1000)
  release()
  s.quiet()
  g.wait(function() return s.staged() == newer end, "the newer edit is staged last")
  t.eq(t.buffer(copy), older, "the copy keeps every edit to the closed side")
  finish()
  s.kill(copy)
end

s.compare()
insert_held "first"
local first = t.buffer(side)
finish()
s.compare()
s.insert "too late"
local late = t.buffer(side)
finish()
t.git.wait(1000)
release()
s.quiet()
t.eq(s.staged(), first, "nothing writes after the end but the write that ran")
t.eq(t.buffer(copy), first, "the copy of the first text")
t.eq(t.buffer(copy .. "<2>"), late, "the copy of the text that was not staged")
s.kill(copy)
s.kill(copy .. "<2>")

s.compare()
insert_held "from the index side"
s.select "a.txt"
g.point("a.txt", "line 3 changed")
t.lua [[ ned.spawn(function() ned.command.run("git.hunk_stage") end) ]]
t.git.wait(1000)
release()
g.wait(function() return (t.buffer "Messages"):find("Hunk staged", 1, true) end, "the hunk is staged")
s.quiet()
t.ok(s.staged():find("^from the index side\n"), "the comparison's text is in the index:\n" .. s.staged())
t.ok(s.staged():find("line 3 changed", 1, true), "and the hunk:\n" .. s.staged())
finish()

s.compare()
insert_held "before git add"
s.select "a.txt"
local file = t.buffer "a.txt"
t.lua [[ ned.spawn(function() ned.command.run("git.file_stage") end) ]]
t.git.wait(1000)
release()
g.wait(function() return s.staged() == file end, "the file is staged")
s.quiet()
t.eq(s.staged(), file, "the whole file was staged last")
finish()

local function leave_and_type(line)
  t.lua(([[
    for _, window in ipairs(ned.window.list()) do
      if window.buffer.name == "a.txt" then window:set_buffer(ned.buffer.get("Messages")) end
    end
    ned.buffer.get(%q):insert(0, %q)
  ]]):format(side, line .. "\n"))
end
s.compare()
local before = s.staged()
leave_and_type "after the window left"
local text = t.buffer(side)
s.quiet()
t.eq(s.staged(), before, "an edit after the window left")
t.keys "C-x o C-x o"
t.eq(t.buffer(side), nil, "the next commands end the comparison")
t.eq(t.buffer(copy), text, "the copy")
s.kill(copy)
t.open(g.dir .. "/a.txt")
g.command "window.delete_others"

s.compare()
insert_held "running"
local running = t.buffer(side)
leave_and_type "waiting"
text = t.buffer(side)
release()
s.quiet()
t.eq(s.staged(), running, "no write starts once the window left")
t.keys "C-x o C-x o"
t.eq(t.buffer(copy), text, "the copy has both")
