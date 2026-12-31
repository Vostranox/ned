-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
t.config "ned.opt.frame.opacity = 68"
t.lua [[
  ned.opt.frame.opacity = 48
  ned.opt.frame.opacity = 50
  ned.opt.keys.fallbacks = {}
  ned.option.reset("frame.opacity")
  ned.option.reset("keys.fallbacks")
]]
t.settle()
t.eq(t.lua "return ned.opt.frame.opacity", 68)
t.eq(t.lua [[return ned.option.info("frame.opacity").source.kind]], "unit")
t.eq(t.lua 'return ned.opt.keys.fallbacks["C-i"]', "TAB")
t.eq(t.lua [[return ned.option.info("keys.fallbacks").source.kind]], "scheme")

t.lua [[ ned.opt.keys.leader_alt = "C-c <f9>" ]]
t.scheme "ned-adv360"
t.eq(t.lua "return ned.opt.keys.leader_alt", "C-c <f9>")
t.lua [[ ned.option.reset("keys.leader_alt") ]]
t.settle()
t.eq(t.lua "return ned.opt.keys.leader_alt", "M-m")
