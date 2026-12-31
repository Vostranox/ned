-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
local first = g.git("rev-parse", "refs/stash")
g.git("stash", "push", "-m", "second", "--", "b.py")
g.git("stash", "store", "-m", "copy", first)
g.command("git.status_dwim")
g.point("demo", "Stashes (3)")
t.keys "M-4"
g.point("demo", "modified   a.txt")
t.keys ";"
local function check_pair(keys)
  t.keys(keys)
  g.wait(function()
    return t.screen():find('Drop 2 stashes (stash@{0} "copy", stash@{1} "On main: second")?', 1, true)
  end, keys .. " drops only the selected stashes despite the file mark")
  t.keys "n"
  t.ok(t.git.wait(20000))
end
for _, keys in ipairs { "k", "h k", "z k" } do
  t.lua [[
    local text = ned.buffer.current():text()
    local mark = assert(text:find("stash@{0}", 1, true)) - 1
    local head = assert(text:find("stash@{2}", 1, true)) - 1
    ned.view.current():set_selections({{head = head, mark = mark}}, {region = "active"})
  ]]
  check_pair(keys)
end
for i = 0, 1 do
  g.point("demo", "stash@{" .. i .. "}")
  t.keys ";"
end
g.point("demo", "stash@{2}")
check_pair("k")
check_pair("h k")
t.keys "M-U"
g.point("demo", "stash@{2}")
t.keys "k"
g.selected("stash@{2}")
t.keys "C-g ;"
g.point("demo", "Head:")
t.keys "k"
g.wait(function() return t.screen():find("Drop stash@{2}", 1, true) end, "Drop the marked original")
t.keys "y"
g.point("demo", "Stashes (2)")
t.eq(g.git("stash", "list", "--format=%gs"), "copy\nOn main: second")

local before = g.git("diff", "--", "a.txt")
g.point("demo", "modified   a.txt")
t.keys ";"
g.point("demo", "stash@{0}")
t.keys "k"
g.selected("stash@{0}")
t.keys "RET"
g.point("demo", "Stashes (1)")
t.eq(g.git("diff", "--", "a.txt"), before)
t.eq(g.git("stash", "list", "--format=%gs"), "On main: second")
