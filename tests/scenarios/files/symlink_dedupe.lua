-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Visits through a symlink and through its target share one buffer.

local t = ned.test
t.area_keys()
local target = t.file("real/target.txt", "shared\n")
local link = target:gsub("real/target%.txt$", "link.txt")
t.symlink(target, link)

t.open "real/target.txt"
local buffers = t.lua "return #ned.buffer.list()"
t.open "../link.txt"
t.expect_echo_match "link%.txt and .*target%.txt are the same file"
t.eq(t.lua "return #ned.buffer.list()", buffers, "no second buffer")
t.eq(t.lua "return ned.buffer.current().name", "target.txt", "the window shows the target's buffer")
t.keys "x"
t.expect_text("target.txt", "xshared\n")

-- Save As can still create an ordinary file through a dangling symlink.
local writable = link:gsub("link%.txt$", "writable.txt")
local dest = link:gsub("link%.txt$", "saved.txt")
t.symlink(dest, writable)
t.keys "C-x C-w"
t.type(writable)
t.keys "RET"
t.settle()
local f = assert(io.open(dest, "rb"))
t.eq(f:read("a"), "xshared\n")
f:close()
