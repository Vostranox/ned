-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Invalid text stays in the prompt for correction, without changing the option.
local t = ned.test
t.scheme "emacs"
t.open(t.file("memo.txt", "untouched\n"))

local function input()
  return t.lua "return ned.buffer.current():text()"
end

t.keys "M-x settings.change RET frame.size RET 1200x RET"
t.ok(input():find("1200x$"), t.screen())
t.eq(t.lua "return ned.opt.frame.size", "")
t.keys "800 RET"
t.eq(t.lua "return ned.opt.frame.size", "1200x800")

t.keys "M-x settings.change RET frame.size RET 500x RET C-g"
t.eq(t.lua "return ned.opt.frame.size", "1200x800")
t.eq(t.lua "return ned.buffer.current().name", "memo.txt")

t.keys "M-x settings.change RET buffers.narrow_keys RET C-a C-k"
t.type [[{ agents = "x"]]
t.keys "RET"
t.ok(input():find("TOML", 1, true) and input():find('{ agents = "x"$'), t.screen())
t.eq(t.lua "return ned.opt.buffers.narrow_keys.agents", "a")
t.type " }"
t.keys "RET"
t.eq(t.lua "return ned.opt.buffers.narrow_keys.agents", "x")

t.keys "M-x settings.change RET env.vars RET"
t.type [[ONE = first, "ONE" = second]]
t.keys "RET"
t.ok(input():find('Repeated name "ONE"', 1, true) and input():find("second$"), t.screen())
t.eq(t.lua "return ned.opt.env.vars.ONE", nil)
t.keys "C-a C-k"
t.type [[ONE = first, "TWO" = second]]
t.keys "RET"
t.eq(t.lua "return ned.opt.env.vars.ONE", "first")
t.eq(t.lua "return ned.opt.env.vars.TWO", "second")
t.expect_text("memo.txt", "untouched\n")
