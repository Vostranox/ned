-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip
-- A protected row blocks the entire cut and leaves the rectangle, kill ring and clipboard intact.

local t = ned.test
t.scheme "ned-adv360"
t.open(t.file("source.txt", "old"))
t.keys(t.documented_key("normal", "edit.kill_region_or_line"))
t.settle()
t.eq(t.ext("clip", "clipboard"), "old")
t.open(t.file("target.txt", "abc\ndef"))
t.lua [[ ned.buffer.current():set_span(5, 6, { read_only = true }) ]]
for _, command in ipairs { "move.right", "select.rectangle_toggle", "move.down", "move.right" } do
  t.keys(t.documented_key("normal", command))
end
t.keys(t.documented_key("normal", "edit.kill_region_or_line"))
t.settle()
t.ok(t.screen():find("read%-only"), t.screen())
local state = t.ext("clip", "state")
t.eq(state.text, "abc\ndef")
t.eq(state.ring[1], "old")
t.eq(t.ext("clip", "clipboard"), "old")
t.eq(state.head, 6)
t.eq(state.mark, 1)
t.ok(state.active and state.rect)
