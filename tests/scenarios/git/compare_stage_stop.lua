-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, pointer, proc

-- Git delays must neither revive undone edits nor lose text from a stopped write.
local t = ned.test
local hook = [[
marks=$(dirname "$0")
case " $* " in
  *" apply --cached "*) ;;
  *) exit 0 ;;
esac
test -f "$marks/hold" || exit 0
: > "$marks/reached"
while test -f "$marks/hold"; do sleep 0.02; done
]]
local marks = t.file("held-before", hook):match("^(.*)[/\\]")
local before_git = t.proc.script(marks .. "/held-before", "before_git")
local after_git = t.proc.script(t.file("held-after", hook), "after_git")
local s = dofile(t.root() .. "/tests/data/git/staging.lua")
local g, side, copy = s.g, s.side, s.copy

local function hold(program)
  t.lua(("ned.opt.git.program = %q"):format(program))
  os.remove(marks .. "/reached")
  assert(io.open(marks .. "/hold", "w")):close()
end
local function release()
  assert(os.remove(marks .. "/hold"))
end
local function reached()
  for _ = 1, 500 do
    local file = io.open(marks .. "/reached")
    if file then return file:close() end
    t.git.busy(20)
  end
  t.ok(false, "git did not get to the write")
end
local function stop()
  g.command "git.process_kill"
  g.wait(function() return t.screen():find("Kill git ", 1, true) end, "the question")
  t.keys "y"
  s.quiet()
end

s.compare()
s.select(side)
local before = t.buffer(side)
hold(after_git)
s.insert "taken back"
reached()
t.eq(s.staged(), "taken back\n" .. before, "the index has the edit already")
g.command "compare.undo"
t.eq(t.buffer(side), before, "the undo")
local frame = t.lua "return ned.frame.current().id"
t.ext("pointer", "focus", frame, false)
t.git.wait(1000)
t.eq(t.buffer(side), before, "the refresh does not bring the edit back")
release()
g.wait(function() return s.staged() == before end, "the undo is staged")
s.quiet()
t.ext("pointer", "focus", frame, true)
t.eq(t.buffer(side), before)
g.command "compare.redo"
t.eq(t.buffer(side), "taken back\n" .. before, "the undo history is kept")
g.wait(function() return s.staged() == t.buffer(side) end, "the redo is staged")

local index = s.staged()
hold(before_git)
s.insert "first"
reached()
s.insert "second"
local text = t.buffer(side)
s.says("Not staged: your text is in " .. copy, stop)
release()
s.quiet()
t.eq(s.staged(), index, "a stop starts no other write")
t.eq(t.buffer(copy), text, "the copy has both edits")
s.insert "third"
g.wait(function() return s.staged() == "third\n" .. text end, "the next edit stages all")
g.wait(function() return t.buffer(copy) == nil end, "the copy goes")

hold(after_git)
s.insert "stored"
reached()
text = t.buffer(side)
s.insert "typed after it"
local all = t.buffer(side)
s.says("Not staged: your text is in " .. copy, stop)
release()
s.quiet()
t.eq(s.staged(), text)
g.command "compare.end"
s.quiet()
t.eq(t.buffer(side), nil)
t.eq(t.buffer(copy), all, "the copy has the later edit too")
t.eq(s.staged(), text, "the end stages nothing")
s.kill(copy)

s.compare()
s.select(side)
before = t.buffer(side)
hold(after_git)
s.insert "undone"
reached()
g.command "compare.undo"
s.says("Not staged: your text is in " .. copy, stop)
release()
s.quiet()
t.eq(s.staged(), "undone\n" .. before)
t.eq(t.buffer(side), before, "nothing puts the edit back")
t.eq(t.buffer(copy), before)
g.command "compare.end"
s.quiet()
t.eq(t.buffer(copy), before, "the copy stays after the end")

s.kill(copy)

s.compare()
hold(before_git)
s.insert "in flight"
reached()
s.insert "later"
text = t.buffer(side)
g.command "compare.end"
t.eq(t.buffer(copy), text)
s.insert("mine", copy)
t.lua [[ ned.spawn(function() ned.command.run("server.restart") end) ]]
g.wait(function() return t.screen():find("Stop it and restart?", 1, true) end, "restart asks about the write")
t.keys "y"
g.wait(function() return t.buffer(copy .. "<2>") == text end, "restart keeps the original before Git answers")
s.insert("another edit", copy .. "<2>")
t.lua(("local b = ned.buffer.get(%q); b:replace(0, b:len(), %q)"):format(copy .. "<2>", text))
s.says("Not staged: your text is in " .. copy .. "<3>", stop)
release()
s.quiet()
t.eq(t.buffer(copy), "mine\n" .. text, "the user's copy stays")
t.eq(t.buffer(copy .. "<2>"), text, "the second edited copy stays")
t.eq(t.buffer(copy .. "<3>"), text, "the last text of the closed side")
t.eq(s.get(copy .. "<3>", "modified"), true)
