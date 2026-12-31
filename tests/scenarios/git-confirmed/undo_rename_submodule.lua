-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local g = assert(loadfile(t.root() .. "/tests/data/git/prompt-at-point.lua"))("super")
local before = g.git("rev-parse", "HEAD:sub")
g.git("mv", "sub", "moved")
t.open(g.dir .. "/moved/README")
t.lua [[ draft = ned.buffer.current(); draft:insert(0, "draft ") ]]
t.open(g.dir .. "/a.txt")
t.keys "C-x g"
t.ok(t.git.wait(20000))
t.keys "M-2"
g.point("super", "sub -> moved")
t.keys "k"
g.wait(function() return t.screen():find("Undo rename sub -> moved", 1, true) end, "undo the gitlink move")
t.keys "y"
g.wait(function() return t.lua("return draft.path"):gsub("\\", "/"):find("/sub/README", 1, true) end,
  "the file inside the submodule follows the move")
t.ok(t.git.wait(20000))
t.eq(g.git("rev-parse", ":sub"), before)
t.eq(g.git("-C", "sub", "rev-parse", "HEAD"), before)
