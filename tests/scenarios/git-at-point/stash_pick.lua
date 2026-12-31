-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local original = g.git("rev-parse", "refs/stash")
g.git("stash", "push", "-m", "middle", "--", "b.py")
g.git("stash", "store", "-m", "copy", original)
g.command("git.status_dwim")
g.point("demo", "Stashes (3)")
t.keys "M-4"
g.point("demo", "stash@{2}")
g.command("git.stash_pick")
g.wait(function()
  local current = t.lua "local s = ned.picker.session(); return s and s.current"
  return current and current:find("stash@{2}", 1, true)
end, "The picker defaults to the original entry")
t.keys "RET"
g.point("stash: demo", "stash@{2}")
t.keys "k"
g.selected("stash@{2}")
t.keys "RET"
g.wait(function() return g.git("stash", "list", "--format=%gs") == "copy\nOn main: middle" end,
  "Drop from the picker leaves the newer copy")
