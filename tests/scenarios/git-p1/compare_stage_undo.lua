-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, proc

-- Git already applied the edit. Hold its reply until the undo and a switch to a read-only comparison.
local t = ned.test
local hook = t.file("held-stage", [[
case " $* " in
  *" apply --cached "*)
    if test -f .git/hold; then
      mv .git/hold .git/held
      while test -f .git/held; do sleep 0.02; done
    fi ;;
esac
]])
local s = dofile(t.root() .. "/tests/data/git/staging.lua")
local g = s.g
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(hook, "after_git")))
local held = g.dir .. "/.git/held"
local function undo_while_writing()
  s.compare()
  local before = s.staged()
  s.select(s.side)
  assert(io.open(g.dir .. "/.git/hold", "w")):close()
  s.insert "first"
  g.wait(function()
    local f = io.open(held)
    if f then f:close() end
    return f ~= nil
  end, "the edit has been applied")
  t.eq(s.staged(), "first\n" .. before)
  g.command "compare.undo"
  t.eq(t.buffer(s.side), before)
  return before
end

local before = undo_while_writing()
s.select "a.txt"
s.open "git.compare_unstaged"
g.wait(function() return s.get(s.side, "read_only") == true end, "a read-only comparison")
assert(os.remove(held))
g.wait(function() return s.staged() == before end, "the in-flight edit is undone")
-- The comparison rereads the index asynchronously after the write finishes.
g.wait(function()
  return t.buffer(s.side) == before and t.buffer(s.copy) == nil
end, "the read-only comparison has refreshed and the staging draft is gone")
s.quiet()
t.eq(t.buffer(s.side), before, "the new comparison follows the index")
t.eq(t.buffer(s.copy), nil, "Git holds the text again")

g.command "compare.end"
s.quiet()
before = undo_while_writing()
t.lua(("ned.spawn(function() ned.command.run('compare.buffers', { %q, 'Messages' }) end)"):format(s.side))
g.wait(function()
  return t.lua "for _, w in ipairs(ned.window.list()) do if w.buffer.name == 'Messages' then return true end end"
end, "the comparison with Messages")
s.insert "ordinary edit"
assert(os.remove(held))
g.wait(function() return s.staged() == before end, "the undo survives the handoff")
s.quiet()
t.eq(s.staged(), before, "only the undo from the staging comparison is applied")
t.eq(t.buffer(s.side), "ordinary edit\n" .. before, "the ordinary edit stays in its buffer")
