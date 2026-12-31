-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The settings provider completes unused TOML keys and their values without a language server.

local t = ned.test
t.area_keys()
local ok, err = t.config [[ ned.keymap.set("global", "C-f", "complete.at_point") ]]
t.ok(ok, err)

local config = t.lua "return ned.dirs.config"
local file = config .. "/settings.toml"
local f = assert(io.open(file, "wb"))
f:write "[ui]\ntheme = \"dusk\"\n\n"
f:close()
t.open(file)

local function popup()
  local out = {}
  for line in t.buffer("completion-popup"):gmatch("[^\n]+") do
    local row = line:match("^%s*(.-)%s*$")
    if row ~= "" then
      out[#out + 1] = row
    end
  end
  return table.concat(out, "\n")
end

local function complete(text)
  t.lua(([[
    local b = ned.buffer.current()
    local line = b:pos({ line = 3 })
    b:delete(line, b:len())
    b:insert(line, %q)
    local v = ned.view.current()
    v:set_selections({ b:len() })
  ]]):format(text))
  t.keys "C-f"
  t.settle()
  return popup()
end

local keys = complete "line_n"
t.ok(keys:find("line_numbers", 1, true), "a key of [ui]:\n" .. keys)
t.ok(keys:find("relative", 1, true), "annotated with its default:\n" .. keys)
t.keys "C-g"
-- Word completion can still offer theme. Only the settings candidate has documentation.
local set = complete "the"
t.ok(not set:find("theme%s+%S"), "theme is set in [ui] already:\n" .. set)
t.keys "C-g"

local values = complete "line_numbers = "
for _, value in ipairs { '"relative"', '"absolute"', '"off"' } do
  t.ok(values:find(value, 1, true), value .. " is a value of ui.line_numbers:\n" .. values)
end
t.keys "TAB"
t.settle()
t.ok(t.buffer("settings.toml"):find('line_numbers = "relative"', 1, true), t.buffer("settings.toml"))

local tables = complete "[comp"
t.ok(tables:find("completion", 1, true), "the tables in a header:\n" .. tables)
t.keys "C-g"
