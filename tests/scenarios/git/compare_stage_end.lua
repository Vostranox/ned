-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

-- Closing a staging comparison preserves any index edits Git has yet to confirm.
local t = ned.test
local s = dofile(t.root() .. "/tests/data/git/staging.lua")
local g, side, copy = s.g, s.side, s.copy

local function run(command)
  t.lua(("ned.spawn(function() ned.command.run(%q) end)"):format(command))
end

local ways = {
  { "compare.end in the file's window", from = "a.txt", run = "compare.end" },
  { "compare.end in the index's window", from = side, run = "compare.end" },
  { "closing the index's window", from = side, run = "window.delete" },
  { "closing the file's window", from = "a.txt", run = "window.delete" },
  { "closing the other window", from = "a.txt", run = "window.delete_others" },
  { "quitting the index's window", from = side, run = "window.quit" },
  { "ending it as a comparison with HEAD", from = "a.txt", run = "compare.with_head" },
  { "another file in the index's window", from = side, open = "b.py", windows = 2 },
  { "another file in the file's window", from = "a.txt", open = "b.py" },
  { "killing the file's buffer", from = "a.txt", kill = "a.txt" },
  { "killing the index's buffer", from = side, kill = side, windows = false },
}

local function finish(way)
  s.select(way.from)
  if way.run then
    run(way.run)
  elseif way.open then
    t.open(g.dir .. "/" .. way.open)
  else
    t.lua(("local b = ned.buffer.get(%q); ned.spawn(function() b:kill() end)"):format(way.kill))
  end
end

local function rest()
  t.eq(t.buffer(side), nil, "the index's side goes with the comparison")
  t.open(g.dir .. "/a.txt")
  run "window.delete_others"
  t.settle()
  t.eq(s.windows(), 1)
end

for i, way in ipairs(ways) do
  local what = way[1]
  s.compare()
  t.git.lock(g.dir)
  s.insert("only " .. i)
  t.ok(t.git.busy(10000), "the write waits for the index")
  local text = t.buffer(side)
  finish(way)
  t.eq(t.buffer(copy), text, what .. ": the copy while git stores the text")
  t.eq(s.get(copy, "modified"), true, "the copy is unsaved")
  t.eq(s.get(copy, "mode"), s.get("a.txt", "mode") or "text", "the copy has the file's mode")
  t.git.unlock(g.dir)
  g.wait(function() return s.staged() == text end, what .. ": the write that ran ends")
  g.wait(function() return t.buffer(copy) == nil end, what .. ": the copy goes")
  if way.windows ~= false then t.eq(s.windows(), way.windows or 1, what) end
  rest()

  s.compare()
  t.git.lock(g.dir)
  s.insert("first " .. i)
  t.ok(t.git.busy(10000), "the write waits for the index")
  local first = t.buffer(side)
  s.insert("second " .. i)
  text = t.buffer(side)
  s.says("Not staged: your text is in " .. copy, function()
    finish(way)
    t.eq(t.buffer(copy), text, what .. ": the copy has both edits")
    t.git.unlock(g.dir)
  end)
  s.quiet()
  t.eq(s.staged(), first, what .. ": no write starts after the end")
  t.eq(t.buffer(copy), text, what .. ": the copy stays")
  s.kill(copy)
  rest()

  s.compare()
  t.git.lock(g.dir)
  s.says("index.lock", function() s.insert("refused " .. i) end)
  text = t.buffer(side)
  t.eq(t.buffer(copy), text, "the copy of the refused text")
  t.git.unlock(g.dir)
  s.says("Not staged: your text is in " .. copy, function() finish(way) end)
  t.ok(t.screen():find("Not staged: your text is in " .. copy, 1, true), what .. ": the line shows:\n" .. t.screen())
  s.quiet()
  t.eq(t.buffer(copy), text, what .. ": the copy of the refused text stays")
  t.eq(t.buffer(copy .. "<2>"), nil, what .. ": one copy")
  t.eq(s.staged(), first, what .. ": nothing tries again")
  s.kill(copy)
  rest()
end

g.command "frame.new"
t.settle()
t.eq(t.lua "return #ned.frame.list()", 2)
s.compare()
s.select(side)
t.git.lock(g.dir)
s.insert "in a frame"
t.ok(t.git.busy(10000), "the write waits for the index")
s.insert "that closes"
local text = t.buffer(side)
g.command "frame.delete"
t.settle()
t.eq(t.lua "return #ned.frame.list()", 1)
t.eq(t.buffer(side), nil, "the end of the comparison")
t.eq(t.buffer(copy), text, "the copy when the frame closes")
t.git.unlock(g.dir)
s.quiet()
t.eq(t.buffer(copy), text)
