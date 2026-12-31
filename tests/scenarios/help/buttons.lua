-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Help buttons accept keyboard activation and clicks released on the same button.
-- ext: pointer

local t = ned.test
t.area_keys()
t.resize(120, 30)
t.lua [[
  _G.shown = 0
  ned.on("command.post", function(ev)
    if ev.command == "help.show" then _G.shown = _G.shown + 1 end
  end)
]]

local function describe()
  t.keys "C-h v ui.theme RET"
  t.settle()
end

local function find(text)
  local at = t.lua(([[
    for _, v in ipairs(ned.window.list()) do
      if v.buffer.name == "Help" then
        local row = 0
        for line in (v:screen_text() .. "\n"):gmatch("([^\n]*)\n") do
          local col = line:find(%q, 1, true)
          if col then return row .. " " .. (col - 1) end
          row = row + 1
        end
      end
    end
    return ""
  ]]):format(text))
  local row, col = at:match("^(%d+) (%d+)$")
  t.ok(row, text .. " shows in Help:\n" .. t.screen())
  return tonumber(row), tonumber(col)
end

local function point()
  return t.lua [[
    for _, v in ipairs(ned.window.list()) do
      if v.buffer.name == "Help" then return tostring(v:selections()[1].head) end
    end
    return ""
  ]]
end

local function button_command_at_point()
  t.keys "M-x"
  t.type "button.press"
  t.settle()
  local command = t.lua "return ned.picker.session().current"
  t.keys "C-g"
  t.settle()
  return command
end

describe()
local row, col = find("[init.lua]")
t.eq(t.pointer { kind = "move", buffer = "Help", row = row, col = col + 2 }, "hand", "the hand over a button")
t.eq(t.pointer { kind = "move", buffer = "Help", row = row, col = 2 }, "text", "the I-beam beside it")

t.click { buffer = "Help", row = row, col = col + 2 }
t.settle()
t.eq(t.lua "return tostring(_G.shown)", "1", "a click runs the button's command once")

describe()
row, col = find("[init.lua]")
local before = point()
t.pointer { kind = "press", buffer = "Help", row = row, col = col + 2 }
t.settle()
t.eq(point(), before, "a press on a button moves no point")
t.pointer { kind = "move", buffer = "Help", row = row + 2, col = 1 }
t.pointer { kind = "release", buffer = "Help", row = row + 2, col = 1 }
t.settle()
t.eq(t.lua "return tostring(_G.shown)", "1", "a release off the span runs nothing")

t.click { buffer = "Help", row = row, col = col + 2, clicks = 1 }
t.click { buffer = "Help", row = row, col = col + 2, clicks = 2 }
t.settle()
t.eq(t.lua "return tostring(_G.shown)", "2", "a double click runs it once")

describe()
t.lua(([[
  for _, v in ipairs(ned.window.list()) do
    if v.buffer.name == "Help" then
      v:select()
      local at = v.buffer:text():find("[init.lua]", 1, true)
      v:set_selections({ at })
    end
  end
]]))
t.eq(button_command_at_point(), "button.press", "the palette offers the button at point")
t.keys "RET"
t.settle()
t.eq(t.lua "return tostring(_G.shown)", "3", "RET over a button runs it")
t.keys "M->"
t.eq(button_command_at_point(), nil, "moving off the button removes its command from the palette")
t.keys "RET"
t.settle()
t.expect_echo "No button at point"
t.eq(t.lua "return tostring(_G.shown)", "3", "RET elsewhere runs nothing")
