-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: pointer

-- A popup keeps a row while it can. When it disappears, typing leaves its selection alone.
local t = ned.test
t.area_keys()
t.lua [[ scratch = ned.buffer.current() ]]
t.open(t.file("draft.txt", "keep\n"))
t.lua [[
  main = ned.window.current()
  local draft = main.buffer
  main:set_buffer(scratch)
  popup = ned.display_buffer(draft, "bottom_popup", { rows = 4, select = true })
  popup:set_selections({ { mark = 0, head = 4 } }, { region = "active" })
]]
t.eq(t.lua "return popup:geometry().rows", 4)
t.lua [[
  local other = ned.buffer.create { name = "other" }
  ned.display_buffer(other, "side", { side = "top", rows = 24, select = false })
]]
t.ok(t.lua "return ned.window.current() == popup")
t.eq(t.lua "return popup:geometry().rows", 1, "one row left for the selected popup")

t.resize(80, 3)
t.eq(t.lua "return popup:geometry()", nil)
t.ok(t.lua "return ned.window.current() == main")
t.type "x"
t.expect_text("scratch", "x")
t.expect_text("draft.txt", "keep\n")

t.resize(80, 40)
t.eq(t.lua "return popup:geometry().rows", 4)
t.ok(t.lua "return ned.window.current() == main")
