-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Validate even before the first directory opens.
local t = ned.test
t.lua [[
  ned.opt.dir.omit_files = "^keep"
  ned.opt.dir.guess_shell = { [".*"] = "wc -c" }
  assert(not pcall(ned.option.set, "dir.omit_files", "["))
  assert(not pcall(ned.option.set, "dir.guess_shell", { ["["] = "wc" }))
]]
t.eq(t.lua "return ned.opt.dir.omit_files", "^keep")
t.eq(t.lua 'return ned.opt.dir.guess_shell[".*"]', "wc -c")
