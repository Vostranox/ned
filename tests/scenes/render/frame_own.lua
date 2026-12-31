-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- size: 40x8

-- Frame opacity affects the background while padding leaves a margin around opaque text.

local t = ned.test
t.area_keys()
-- Hide the fixture directory because its process ID changes on every run.
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file("quake.txt", "$ cargo test\n   Compiling ned v0.0.8\n")
t.open "quake.txt"
t.lua [[
  local frame = { frame = ned.frame.current() }
  ned.option.set("frame.opacity", 70, frame)
  ned.option.set("frame.padding_x", 6, frame)
  ned.option.set("frame.padding_y", 6, frame)
]]
t.settle()
t.eq(t.lua [[ return ned.option.get("frame.opacity", "global") ]], 100, "the global value stays")
