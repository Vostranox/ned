-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- Rectangle insertion includes padding and mirrored fields in the 64 MiB limit.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "select.rectangle_toggle")
  ned.keymap.set("global", "<f6>", "edit.delete_backward_dwim")
  ned.snippet.define { key = "mi", body = "<${1:a}$1>" }
]]

-- Three copies leave one byte free. The blank line needs two spaces.
t.lua [[
  ned.buffer.current():insert(0, "abc\n\nabc")
  ned.view.current():set_selections({ { mark = 2, head = 8 } }, { region = "active" })
]]
t.keys "<f9>"
local count = "C-u 2 2 3 6 9 6 2 1 "
for _, key in ipairs { "x", "RET" } do
  t.keys(count .. key)
  t.expect_echo "Rectangle requires more than 64 MiB of text"
  local s = t.ext("clip", "state")
  t.eq(s.text, "abc\n\nabc")
  t.ok(s.active and s.rect and s.count == 1 and s.mark == 2 and s.head == 8)
end

t.keys "<f6>"
t.keys(count .. "x")
t.expect_echo "Rectangle requires more than 64 MiB of text"
local s = t.ext("clip", "state")
t.eq(s.text, "ab\n\nab")
t.eq(s.count, 3)
t.type "Y"
t.expect_text("scratch", "abY\n  Y\nabY")

-- The 1024 mirrors leave no room for padding.
local rows = "a" .. ("\n"):rep(1023)
t.open(t.file("field.txt", rows .. "mi"))
t.keys "M-> TAB"
t.lua [[
  local v = ned.view.current()
  v:set_selections({ { mark = 1, head = v:selections()[1].head } }, { region = "active" })
]]
t.keys "<f9>"
t.eq(t.lua [[ return ned.keymap.lookup("x").cmd ]], "snippet.self_insert")
t.keys "C-u 6 5 5 3 6 x"
t.expect_echo "Rectangle requires more than 64 MiB of text"
t.expect_text("field.txt", rows .. "<aa>")
