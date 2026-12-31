-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: watch, pointer

local t = ned.test
t.scheme "emacs"
t.resize(162, 32)
t.lua [[ned.option.set("modeline.conflict_mark", false)]]
local path = t.file("sample.txt", "original\n")
t.open(path)
t.lua [[ned.buffer.current():insert(0, "mine ")]]
t.record_rows()
t.file("sample.txt", "theirs\n")
t.ext("watch", "inject", path, "modified")
t.settle()

local line = t.lua "return ned.modeline.format()"
local at = assert(line:find("changed on disk", 1, true))
local frames = t.ext("pointer", "layouts")
local echo = tonumber(frames[#frames]:match("echo=RectPx { x: %d+, y: (%d+)"))
t.click{x = (utf8.len(line:sub(1, at - 1)) + 3) * 8 + 4, y = echo - 10, button = "left"}
t.settle()
t.eq(t.lua "return ned.buffer.current().name", "disk diff")
