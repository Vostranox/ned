-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.open(t.file("search.txt", "alpha beta gamma\n"))
t.lua [[ ned.opt.append("jump.commands", "search.forward") ]]
local function point()
  return t.lua "return ned.view.current():selections()[1].head"
end

t.keys "M-x jump.clear RET C-s"
t.type "beta"
t.keys "RET"
t.eq(point(), 10)
t.keys "M-x jump.back RET"
t.eq(point(), 0, "the accepted search owns the listed starter's jump")
t.keys "C-s"
t.type "gamma"
t.keys "C-g"
t.eq(point(), 0)
t.keys "M-x jump.forward RET"
t.eq(point(), 10, "cancelling the next search keeps the accepted jump")
