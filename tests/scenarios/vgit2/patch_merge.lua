-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Git would omit a selected merge. Do not leave a shorter patch series behind.
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("merged")
g.command("git.log_current")
g.point("log: merged", "X on main")
t.ok(t.git.wait(20000))
local text = t.buffer("log: merged")
local first, last = text:find("Merge branch", 1, true), text:find("X on main", 1, true)
t.ok(first and last and first < last, text)
t.lua(("ned.view.current():set_selections({{mark = %d, head = %d}}, {region = 'active'})"):format(first, last))
for _, key in ipairs { "W", "c", "c" } do
  t.keys(key)
  t.ok(t.git.wait(20000))
end
g.wait(function() return tostring(t.echo()):find("without merges", 1, true) end, "refuse the incomplete series")
t.eq(g.git("ls-files", "--others", "--", "*.patch"), "")
