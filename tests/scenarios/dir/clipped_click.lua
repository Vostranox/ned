-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: pointer

local t = ned.test
t.resize(80, 24)
local file = ("x"):rep(120) .. ".txt"
local dir = t.file("tree/" .. file, "contents\n"):match("^(.*)[/\\][^/\\]+$")
local listing = t.lua(([[ return ned.dir.open(%q).name ]]):format(dir))
t.settle()

-- The file fills the row below the header, up to the last 8 px of the window.
local right = 80 * 8
local y = 20 + 10
t.eq(t.pointer { kind = "move", x = right - 12, y = y }, "hand", "the last visible letter")
t.eq(t.pointer { kind = "move", x = right - 4, y = y }, "arrow", "the right fringe")
t.click { x = right - 4, y = y }
t.eq(t.lua "return ned.buffer.current().name", listing, "the fringe did not open the file")
t.click { x = right - 12, y = y }
t.eq(t.lua "return ned.buffer.current().name", file, "the visible name still opens the file")
