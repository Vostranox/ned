-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, watch

local t = ned.test
t.scheme "ned-adv360"
local base = "hello   \nworld"
local path = t.file("base.txt", base)
t.open(path)
t.lua [[
  ned.buffer.current():insert(0, "mine ")
  ned.view.current():set_selections({4})
]]
t.settle()
t.file("base.txt", "theirs\n")
t.proc.run("chmod", "0444", path)
t.ext("watch", "inject", path, "modified")
t.settle()

t.keys "C-c m b"
t.settle()
t.ok(t.screen():find("write-protected", 1, true), t.screen())
t.keys "n"
t.settle()
t.expect_text("base.txt", "mine " .. base)
t.eq(t.lua "return ned.view.current():selections()[1].head", 4, "declining keeps point")

t.keys "C-c m b"
t.settle()
t.keys "y"
t.settle()
t.expect_text("base.txt", base)
local saved = assert(io.open(path, "rb"))
t.eq(saved:read("a"), base, "restore preserves spaces and the missing final newline")
saved:close()
t.eq(t.lua "return ned.buffer.current().modified", false)
t.keys "b"
t.expect_text("base.txt", "mine " .. base)
