-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.lua [[ ned.opt.git.side_by_side = "never" ]]
-- Losing the stash answer must not silently select the right patch by default.
g.git("stash", "push", "-m", "newer")

local function visible(text, readonly)
  return t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer:text() == %q and w.buffer.read_only == %s then return true end
    end
    return false
  ]]):format(text .. "\n", tostring(readonly)))
end

for _, stash in ipairs { false, true } do
  g.command("git.status")
  g.point("demo", "Add helper")
  t.keys(stash and "d t" or "d W")
  t.advance(500)
  t.type(stash and "stash@{1}" or "HEAD~2")
  t.keys "RET"
  local file = stash and "stash: demo" or "diff: demo"
  g.point(file, stash and "+stash me" or "+more")
  local left = g.git("show", stash and "stash@{1}^2:README.md" or "HEAD~2:README.md")
  local right = g.git("show", stash and "stash@{1}:README.md" or "HEAD:README.md")
  t.keys "E E"
  g.wait(function() return visible(left, true) and visible(right, stash) end, "both sides of the selected patch")
  t.keys "Q"
end
