-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.git.diff_text = "git" ]]
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("linear")
t.file(g.dir .. "/README.md", "inserted\n# Demo\nmore\n")
g.command("git.diff_unstaged")
g.point("diff: linear", " # Demo")
g.command("git.log_line")
g.wait(function()
  local current = t.lua "local s = ned.picker.session(); return s and s.current"
  return current and current:find("Initial commit", 1, true) and t.screen():find("README.md:2 ", 1, true)
end, "The displayed second line came from the first line of HEAD")
t.keys "C-g"
