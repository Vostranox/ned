-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
local tip = g.git("rev-parse", "HEAD")
local old = g.git("rev-parse", "HEAD~")
g.git("branch", old, tip)
g.git("update-ref", "refs/tags/-test", tip)
g.command("git.status_dwim")
g.point("linear", "Tag:")
t.keys "M-w"
g.wait(function() return t.echo() == tip end, "Copy the tag's commit")
t.keys "y y"
g.point("refs: linear", old)
t.keys "h"
t.ok(t.git.wait(20000))
for _, key in ipairs { "a", "3", "v", "k", "s", "N", "u" } do
  t.ok(t.lua(("local k = ned.keymap.lookup(%q); return not k or k.cmd ~= 'menu.dispatch'"):format(key)), key)
end
t.eq(t.lua [[return ned.keymap.lookup("S").cmd]], "menu.dispatch", "Stage all remains available")
t.keys "C-g"
for _, name in ipairs { old, "-test" } do
  g.point("refs: linear", name)
  t.keys "RET"
  g.point("revision: linear", tip)
  t.keys "q"
end
