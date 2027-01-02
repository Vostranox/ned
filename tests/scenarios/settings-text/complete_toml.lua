-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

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

local function complete(text, after)
  after = after or ""
  t.lua(([[
    local b = ned.buffer.current()
    local line = b:pos({ line = 3 })
    b:delete(line, b:len())
    b:insert(line, %q)
    local v = ned.view.current()
    v:set_selections({ b:len() - %d })
  ]]):format(text .. after, #after))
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

local quoted = complete "['completion'] # popup\n'auto' = 'inline_u"
t.ok(quoted:find("inline_unique", 1, true), "a value under a quoted header:\n" .. quoted)
t.keys "C-g"

local platform = t.lua "return ned.os"
local backends = complete "[render]\nbackend = "
local function offered(name)
  return backends:find('"' .. name .. '"', 1, true) ~= nil
end
t.ok(offered "auto", backends)
t.eq(offered "vulkan", platform ~= "macos", backends)
t.eq(offered "metal", platform == "macos", backends)
t.eq(offered "dx12", platform == "windows", backends)
t.keys "C-g"

-- Keep both quotes, including when a dotted key is one field of a table.
local function accept(before, after, expected)
  complete(before, after)
  t.keys "TAB"
  t.settle()
  t.eq(t.buffer("settings.toml"), '[ui]\ntheme = "dusk"\n' .. expected)
end

accept("'line_n", "ers' = 'off'", "'line_numbers' = 'off'")
accept('["completi', '"]', '["completion"]')
accept('[agents]\n"claude.int', '" = false', '[agents]\n"claude.integration" = false')

-- A cursor before a literal must not insert another quoted string beside it.
t.lua [[
  local b = ned.buffer.current()
  local start = b:pos({ line = 3 })
  local prefix = "line_numbers = "
  local a = prefix .. '"off"\n'
  b:delete(start, b:len())
  b:insert(start, a .. prefix .. '"relative"')
  ned.view.current():set_selections({ start + #prefix, start + #a + #prefix }, { primary = 2 })
]]
t.keys "C-f"
t.settle()
t.keys "TAB"
t.settle()
t.type "!"
t.eq(t.buffer("settings.toml"), '[ui]\ntheme = "dusk"\nline_numbers = !"off"\nline_numbers = "relative"!')
