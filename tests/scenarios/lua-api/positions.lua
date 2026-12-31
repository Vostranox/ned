-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Position tables convert 1-based lines and 0-based columns in different units to byte offsets.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("test.fill", {
    doc = "Fill the buffer with two lines.",
    run = function(cx) cx.buffer:insert("héllo\n\twörld\n") end,
  })
  ned.keymap.set("global", "<f5>", "test.fill")
]]
t.ok(ok, err)
t.keys "<f5>"
t.lua "b = ned.buffer.current()"

-- Line 2 starts at byte 7 and its ö occupies bytes 9 and 10.
t.eq(t.lua "return b:pos{ line = 2 }", 7, "a line's start")
t.eq(t.lua "return b:pos{ line = 2, col = 2 }", 9, "characters by default")
t.eq(t.lua "return b:pos{ line = 2, col = 3 }", 11, "after the two-byte character")
t.eq(t.lua [[return b:pos{ line = 2, col = 3, unit = "byte" }]], 9, "a byte column inside a character")
t.eq(t.lua [[return b:pos{ line = 1, col = 2, unit = "utf16" }]], 3, "UTF-16 code units")
t.eq(t.lua [[return b:pos{ line = 1, unit = "utf16" }]], 0, "the column defaults to zero")
t.eq(t.lua [[return b:pos{ line = 2, col = 4, unit = "display" }]], 8, "the TAB fills four cells")
t.eq(t.lua "return b:pos{ line = 1, col = 99 }", 6, "a column past the line clamps to its end")
t.eq(t.lua "return b:pos(5)", 5, "a byte offset is itself")

t.eq(t.lua "local p = b:line_col(9) return p.line .. ':' .. p.col .. ':' .. p.unit", "2:2:char")
t.eq(t.lua [[local p = b:line_col(11, "byte") return p.line .. ":" .. p.col]], "2:4")
t.eq(t.lua [[local p = b:line_col(9, "display") return p.col]], 5)
t.eq(t.lua "return b:pos(b:line_col(11))", 11, "a position table round-trips")

t.eq(t.lua "return b:line(2)", "\twörld", "a line without its break")
t.eq(t.lua "return b:line(3)", "", "the empty line after the last break")
t.eq(t.lua "return b:line(4)", nil, "past the last line")
t.eq(t.lua "return b:line_count()", 2)
t.eq(t.lua "return b:len()", 15)
t.eq(t.lua "return b:text({ line = 2, col = 1 }, { line = 2, col = 3 })", "wö", "ranges take position tables")
t.eq(t.lua "return b:text(0, 3)", "hé")

local refused = t.lua [[local ok, e = pcall(function() return b:pos{ line = 0 } end) return e.kind .. " " .. e.message]]
t.ok(refused:find("^invalid_argument t%.lua:1: line 0 is not a line"), refused)

for _, bad in ipairs { "-1", "1.5", "{ col = 1 }", "'x'" } do
  local kind = t.lua(("local ok, e = pcall(b.pos, b, %s) return not ok and e.kind"):format(bad))
  t.eq(kind, "invalid_argument", bad)
end
