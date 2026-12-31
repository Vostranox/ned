-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Large files stream into their mode without prompting and become editable once fully loaded.

local t = ned.test
t.area_keys()
t.eq(t.lua [[ return (pcall(ned.option.get, "files.large_file_threshold")) ]], false, "no such option")
t.file("big.txt", string.rep("0123456789abcde\n", 6 * 1024 * 1024 // 16))
t.keys "C-x C-f big.txt RET"
t.ok(not t.screen():find("really open", 1, true), "no question")
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "big.txt")
t.eq(t.lua "return ned.buffer.current().mode", "text", "opened in its mode")
t.eq(t.lua "return ned.buffer.current():len()", 6 * 1024 * 1024, "all of it")
t.eq(t.lua "return ned.buffer.current().read_only", false, "editable once in")
t.eq(t.lua "return ned.buffer.current().modified", false)
t.keys "x"
t.eq(t.lua "return ned.buffer.current().modified", true, "it takes the edit")
