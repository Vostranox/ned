-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Quoted settings values preserve paths, commas and equals signs.

local t = ned.test
t.area_keys()

t.keys "M-x"
t.type "settings.change"
t.keys "RET"
t.type "env.vars"
t.keys "RET"
t.type [[ONE = "C:\new", TWO = "C:\temp", THREE = "\\host\path", FOUR = "say \"x,y=z\""]]
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.opt.env.vars.ONE", [[C:\new]])
t.eq(t.lua "return ned.opt.env.vars.TWO", [[C:\temp]])
t.eq(t.lua "return ned.opt.env.vars.THREE", [[\\host\path]])
t.eq(t.lua "return ned.opt.env.vars.FOUR", [[say "x,y=z"]])
