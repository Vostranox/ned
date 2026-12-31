-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Opening Messages shows the most recent entries. A window follows the log until the reader moves up.

local t = ned.test
t.area_keys()

t.lua [[ for i = 1, 100 do ned.message("early %d", i) end ]]
for _, text in ipairs { "one", "two", "three" } do
  t.lua(("ned.message(%q)"):format(text))
  t.settle()
end

local function point()
  return t.lua [[
    local b = ned.buffer.current()
    local at = b:line_col(ned.window.current():selections()[1].head)
    return b:line(at.line) .. "@" .. at.col
  ]]
end

local function ends_window(text)
  return t.lua(([[
    local w, rows, at = ned.window.current(), {}, nil
    for row in w:screen_text():gmatch("[^\n]+") do
      rows[#rows + 1] = row
      if row:find(%q, 1, true) then at = #rows end
    end
    return at ~= nil and #rows - at <= 1 and #rows >= w:geometry().rows - 3
  ]]):format(text))
end

t.lua [[ ned.window.current():set_buffer(ned.buffer.get("Messages")) ]]
t.settle()
t.eq(point(), "three@0", "on the newest entry")
t.ok(ends_window("three"), "the newest entry ends the window: " .. t.screen())
t.ok(t.screen():find("early 99", 1, true), "the entries before it show")

t.lua [[ ned.message("four") ]]
t.settle()
t.eq(point(), "four@0", "the window follows")
t.ok(ends_window("four"), "the new entry ends the window: " .. t.screen())

t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.lua [[ ned.message("five") ]]
t.settle()
t.eq(t.lua "return ned.window.current():selections()[1].head", 0, "the point moved up stays")

t.lua [[ ned.window.current():set_buffer(ned.buffer.get("scratch")) ]]
t.settle()
t.lua [[ ned.message("six") ]]
t.settle()
t.keys "C-x <left>"
t.eq(t.lua "return ned.buffer.current().name", "Messages", "back to Messages")
t.eq(point(), "six@0", "on the newest entry")
t.ok(ends_window("six"), "the newest entry ends the window: " .. t.screen())

t.lua [[ ned.window.current():set_buffer(ned.buffer.get("scratch")) ]]
t.lua [[ ned.message("seven") ]]
t.settle()
t.keys "C-h e"
t.eq(t.lua "return ned.buffer.current().name", "Messages", "the popup is selected")
t.eq(point(), "seven@0", "on the newest entry")
t.ok(ends_window("seven"), "the newest entry ends the popup: " .. t.screen())

t.scheme "ned-adv360"
t.lua [[ ned.message("first line\nsecond line") ]]
t.settle()
t.eq(t.lua "return ned.modal.current()", "normal")
t.lua [[
  local b = ned.buffer.current()
  ned.view.current():set_selections({ b:text():find("second line", 1, true) - 1 })
]]
t.keys "w"
t.eq(t.lua "return (ned.kill.get())", "first line\nsecond line")

t.lua [[
  local b = ned.buffer.current()
  local at = b:text():find("second line", 1, true) - 1
  ned.view.current():set_selections({ { mark = at, head = at + 6 } }, { region = "active" })
]]
t.keys "w"
t.eq(t.lua "return (ned.kill.get())", "second", "the region, not the entry")
