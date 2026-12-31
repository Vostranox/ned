-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
g.git("stash", "push", "-m", "newer")
g.command("git.status_dwim")
g.point("demo", "Stashes (2)")
t.keys "M-4"
g.point("demo", "stash@{0}")
t.keys "C-RET"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().name"), "demo", "No working file on a stash row")
local windows = t.lua "return #ned.window.list()"
g.command("git.preview")
g.wait(function() return (t.buffer("stash: demo") or ""):find("newer", 1, true) end, "Preview")
g.point("demo", "stash@{1}")
t.keys "z l"
g.point("stashes: demo", "stash@{1}")
t.keys "RET"
g.point("stash: demo", "stash@{1}")
t.keys "RET"
t.ok(t.git.wait(20000))
t.eq(t.lua [[
  local n = 0
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "stash: demo" then n = n + 1 end
  end
  return n
]], 1, "Revisiting the title reuses the window")
t.keys "q"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().name"), "stashes: demo")
t.eq(t.lua("return ned.view.current():selections()[1].head"),
  t.buffer("stashes: demo"):find("stash@{1}", 1, true) - 1, "Return to the visited row")
t.keys "q"
t.ok(t.git.wait(20000))
t.eq(t.lua("return ned.buffer.current().name"), "demo")
t.eq(t.lua("return #ned.window.list()"), windows, "Quit leaves no preview split")
t.eq(t.lua("return ned.view.current():selections()[1].head"),
  t.buffer("demo"):find("stash@{1}", 1, true) - 1, "Return to the status row that opened the list")
